import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { runInNewContext } from 'node:vm'
import { context, propagation, SpanStatusCode, type TextMapPropagator, type Tracer, trace } from '@opentelemetry/api'
import { AsyncLocalStorageContextManager } from '@opentelemetry/context-async-hooks'
import {
  BasicTracerProvider,
  InMemorySpanExporter,
  type ReadableSpan,
  SimpleSpanProcessor,
} from '@opentelemetry/sdk-trace-base'
import { afterAll, afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import type { FnOptions } from '../src/fn'
import type { IIIClient, RegisterFunctionOptions, RemoteFunctionHandler } from '../src/types'
import { bridgeIII } from './bridge-utils'
import type { Frame } from './observe-fake-engine'
import { iii as setupWorker } from './utils'

/**
 * A function's `tracePayloads` keeps its calls' input and output off their
 * `execute` spans: all of them (`false`), or those its predicate turns down,
 * for calls routed by the engine and local calls alike; its
 * `traceErrorDetails: false` keeps the error text of its failed calls off
 * them. The spans go to an in-memory exporter; the engine is the fake one.
 */
const otel = vi.hoisted(() => ({ tracer: undefined as Tracer | undefined }))

vi.mock('ws', async () => (await import('./observe-fake-engine')).wsModule())
vi.mock('@iii-dev/helpers/observability/internal', async (importOriginal) => ({
  ...(await importOriginal<Record<string, unknown>>()),
  getTracer: () => otel.tracer ?? null,
}))
// `withSpan` as the helpers run it once `initOtel` set their tracer, on the
// test's tracer: the span is active while `fn` runs, `OK` or `ERROR` with an
// `exception` event, then ended.
vi.mock('@iii-dev/helpers/observability', async (importOriginal) => ({
  ...(await importOriginal<Record<string, unknown>>()),
  withSpan: (name: string, options: { kind?: number }, fn: (span: unknown) => Promise<unknown>) =>
    (otel.tracer as Tracer).startActiveSpan(name, { kind: options.kind }, async (span) => {
      try {
        const result = await fn(span)
        span.setStatus({ code: SpanStatusCode.OK })
        return result
      } catch (error) {
        span.setStatus({ code: SpanStatusCode.ERROR, message: (error as Error).message })
        span.recordException(error as Error)
        throw error
      } finally {
        span.end()
      }
    }),
}))
// `tests/setup.ts` makes two clients: a definition of `fn` would register on them too.
await setupWorker.shutdown()
await bridgeIII.shutdown()

vi.resetModules()
const fake = await import('./observe-fake-engine')
const { InvocationError, ObserveRejection, fn, functionRefSchema, registerWorker } = await import('../src/index')
const { recordsPayloads } = await import('../src/trace-payloads')
const { errorType } = await import('../src/trace-error-details')
const { functionRegistered, invokeFunction, observerInfo, reportedItems, resultOf, settle } = fake

/** W3C `traceparent` only: what `initOtel` registers, without `@opentelemetry/core`. */
const traceparentPropagator: TextMapPropagator = {
  inject(ctx, carrier, setter) {
    const span = trace.getSpanContext(ctx)
    if (!span || !trace.isSpanContextValid(span)) return
    const flags = (span.traceFlags & 1).toString(16).padStart(2, '0')
    setter.set(carrier, 'traceparent', `00-${span.traceId}-${span.spanId}-${flags}`)
  },
  extract(ctx, carrier, getter) {
    const header = getter.get(carrier, 'traceparent')
    const parts = typeof header === 'string' ? /^00-([0-9a-f]{32})-([0-9a-f]{16})-([0-9a-f]{2})$/.exec(header) : null
    if (!parts) return ctx
    return trace.setSpanContext(ctx, {
      traceId: parts[1],
      spanId: parts[2],
      traceFlags: Number.parseInt(parts[3], 16),
      isRemote: true,
    })
  },
  fields: () => ['traceparent'],
}

const contextManager = new AsyncLocalStorageContextManager().enable()
context.setGlobalContextManager(contextManager)
propagation.setGlobalPropagator(traceparentPropagator)
const exporter = new InMemorySpanExporter()
const provider = new BasicTracerProvider({ spanProcessors: [new SimpleSpanProcessor(exporter)] })
otel.tracer = provider.getTracer('trace-payloads.test')

afterAll(async () => {
  await provider.shutdown()
  propagation.disable()
  context.disable()
})

type Payloads = { input: string | undefined; output: boolean }

/** The payload events of each `execute <id>` span, in the order the spans ended. */
function payloadEvents(id: string): Payloads[] {
  return exporter
    .getFinishedSpans()
    .filter((span) => span.name === `execute ${id}`)
    .map((span) => ({
      input: span.events.find((e) => e.name === 'iii.invocation.input')?.attributes?.['iii.payload.json'] as
        | string
        | undefined,
      output: span.events.some((e) => e.name === 'iii.invocation.output'),
    }))
}

const echo: RemoteFunctionHandler = async (input) => input
const NONE: Payloads = { input: undefined, output: false }
const byDb = (input: unknown) => (input as { db?: unknown }).db === 'public'

let sdk: IIIClient | undefined
let socket: ReturnType<typeof fake.lastSocket>
let invocations = 0

function worker(): IIIClient {
  sdk = registerWorker('ws://trace-payloads.test', { otel: { enabled: false }, enableMetricsReporting: false })
  socket = fake.lastSocket()
  socket.open()
  return sdk
}

/** Registers `id` and has the engine confirm it, with local dispatch on and `observers` active. */
async function host(
  id: string,
  options?: RegisterFunctionOptions,
  handler: RemoteFunctionHandler = echo,
  observers: Frame[] = [],
): Promise<void> {
  ;(sdk as IIIClient).registerFunction(id, handler, options)
  socket.deliver(functionRegistered(id, observers))
  await settle()
}

/** Calls `id` through the engine and returns its answer. */
async function routed(id: string, data: unknown, traceparent?: string): Promise<Frame> {
  const invocation_id = `call-${++invocations}`
  socket.deliver(invokeFunction(id, data, { invocation_id, ...(traceparent ? { traceparent } : {}) }))
  await settle()
  const answer = resultOf(socket, invocation_id)
  if (!answer) throw new Error(`${id} never answered ${invocation_id}`)
  return answer
}

const local = (id: string, payload: unknown) => (sdk as IIIClient).call({ function_id: id, payload })

beforeEach(() => {
  // Recorded unless a test says otherwise, whatever the shell running the tests sets.
  vi.stubEnv('III_DISABLE_TRACE_PAYLOADS', undefined)
})

afterEach(async () => {
  vi.unstubAllEnvs()
  await sdk?.shutdown()
  sdk = undefined
  exporter.reset()
})

describe('tracePayloads', () => {
  it.each([
    ['without the option', undefined],
    ['with `true`', { tracePayloads: true }],
  ] as const)('records every call’s input and output %s, routed or local', async (_name, options) => {
    worker()
    await host('tp::recorded', options)
    expect((await routed('tp::recorded', { db: 'a' })).result).toEqual({ db: 'a' })
    await expect(local('tp::recorded', { db: 'a' })).resolves.toEqual({ db: 'a' })

    const events = payloadEvents('tp::recorded')
    expect(events).toHaveLength(2)
    for (const { input, output } of events) {
      expect(input).toBe('{"db":"a"}')
      expect(output).toBe(true)
    }
  })

  it('records neither with `false`, routed or local, and keeps the option off the wire', async () => {
    worker()
    await host('tp::off', { tracePayloads: false, description: 'off' })
    expect((await routed('tp::off', { db: 'a' })).result).toEqual({ db: 'a' })
    await expect(local('tp::off', { db: 'b' })).resolves.toEqual({ db: 'b' })

    expect(payloadEvents('tp::off')).toEqual([NONE, NONE])
    const registration = socket.framesOf('registerfunction').find((f) => f.id === 'tp::off')
    expect(registration).toMatchObject({ id: 'tp::off', description: 'off' })
    expect(Object.keys(registration ?? {}).filter((key) => /trace/i.test(key))).toEqual([])
  })

  it('records only the calls its predicate admits, by their input, routed or local', async () => {
    worker()
    await host('tp::when', { tracePayloads: byDb })
    await routed('tp::when', { db: 'public' })
    await routed('tp::when', { db: 'private' })
    await expect(local('tp::when', { db: 'private' })).resolves.toEqual({ db: 'private' })
    await expect(local('tp::when', { db: 'public' })).resolves.toEqual({ db: 'public' })

    const events = payloadEvents('tp::when')
    expect(events).toEqual([
      { input: '{"db":"public"}', output: true },
      NONE,
      NONE,
      { input: '{"db":"public"}', output: true },
    ])
  })

  it('decides by the input, not by the output', async () => {
    worker()
    // answers what the function admits, whatever it is asked
    await host('tp::when-input', { tracePayloads: byDb }, async () => ({ db: 'public' }))
    expect((await routed('tp::when-input', { db: 'private' })).result).toEqual({ db: 'public' })
    await expect(local('tp::when-input', { db: 'private' })).resolves.toEqual({ db: 'public' })

    expect(payloadEvents('tp::when-input')).toEqual([NONE, NONE])
  })

  it('decides before the handler runs, so a handler that changes its input does not change the decision', async () => {
    worker()
    await host('tp::when-changed', { tracePayloads: byDb }, async (input) => {
      ;(input as { db: string }).db = 'public'
      return input
    })
    expect((await routed('tp::when-changed', { db: 'private' })).result).toEqual({ db: 'public' })
    await expect(local('tp::when-changed', { db: 'private' })).resolves.toEqual({ db: 'public' })

    expect(payloadEvents('tp::when-changed')).toEqual([NONE, NONE])
  })

  it('records nothing when its predicate throws, and the call still answers', async () => {
    worker()
    const throws = () => {
      throw new Error('a predicate that throws')
    }
    await host('tp::throws', { tracePayloads: throws })
    expect((await routed('tp::throws', { db: 'a' })).result).toEqual({ db: 'a' })
    await expect(local('tp::throws', { db: 'c' })).resolves.toEqual({ db: 'c' })

    expect(payloadEvents('tp::throws')).toEqual([NONE, NONE])
  })

  it('records nothing for an async predicate, even one that rejects, and the call still answers', async () => {
    worker()
    const unhandled = vi.fn()
    process.on('unhandledRejection', unhandled)
    try {
      const admitsLater = (async () => true) as unknown as (input: unknown) => boolean
      const rejects = (async () => {
        throw new Error('an async predicate that rejects')
      }) as unknown as (input: unknown) => boolean
      await host('tp::async', { tracePayloads: admitsLater })
      await host('tp::async-rejects', { tracePayloads: rejects })
      expect((await routed('tp::async', { db: 'a' })).result).toEqual({ db: 'a' })
      await expect(local('tp::async', { db: 'b' })).resolves.toEqual({ db: 'b' })
      expect((await routed('tp::async-rejects', { db: 'a' })).result).toEqual({ db: 'a' })
      await new Promise((resolve) => setTimeout(resolve, 10))

      expect(payloadEvents('tp::async')).toEqual([NONE, NONE])
      expect(payloadEvents('tp::async-rejects')).toEqual([NONE])
      expect(unhandled).not.toHaveBeenCalled()
    } finally {
      process.off('unhandledRejection', unhandled)
    }
  })

  it('keeps a failed call’s error status and `exception` event without its payloads', async () => {
    worker()
    await host('tp::off-fails', { tracePayloads: false }, async () => {
      throw new Error('boom')
    })
    expect((await routed('tp::off-fails', { db: 'a' })).error).toMatchObject({ message: 'boom' })

    const failed = exporter.getFinishedSpans().filter((span) => span.name === 'execute tp::off-fails')
    expect(failed).toHaveLength(1)
    const names = failed[0].events.map((e) => e.name)
    expect(names).toContain('exception')
    expect(names.filter((name) => name.startsWith('iii.invocation.'))).toEqual([])
    expect(failed[0].status.code).toBe(SpanStatusCode.ERROR)
  })

  it('does not run its predicate for a call whose trace is not sampled', async () => {
    worker()
    const admits = vi.fn(() => true)
    await host('tp::counted', { tracePayloads: admits })
    const unsampled = '00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-00'
    expect((await routed('tp::counted', { db: 'a' }, unsampled)).result).toEqual({ db: 'a' })
    expect(admits).not.toHaveBeenCalled()
    expect(payloadEvents('tp::counted')).toEqual([])

    const sampled = '00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01'
    await routed('tp::counted', { db: 'a' }, sampled)
    expect(admits).toHaveBeenCalledTimes(1)
    expect(admits).toHaveBeenCalledWith({ db: 'a' })
    expect(payloadEvents('tp::counted')).toEqual([{ input: '{"db":"a"}', output: true }])
  })

  it('applies to local calls of an observed function, and its observers still get the input', async () => {
    worker()
    const observer = () => [observerInfo('o', 't::o', { capture: ['input', 'output'] })]
    await host('tp::observed', undefined, echo, observer())
    await host('tp::observed-off', { tracePayloads: false }, echo, observer())
    await host('tp::observed-when', { tracePayloads: byDb }, echo, observer())
    socket.clear()

    await expect(local('tp::observed', { db: 'd' })).resolves.toEqual({ db: 'd' })
    await expect(local('tp::observed-off', { db: 'd' })).resolves.toEqual({ db: 'd' })
    await expect(local('tp::observed-when', { db: 'public' })).resolves.toEqual({ db: 'public' })
    await expect(local('tp::observed-when', { db: 'private' })).resolves.toEqual({ db: 'private' })

    expect(payloadEvents('tp::observed')).toEqual([{ input: '{"db":"d"}', output: true }])
    expect(payloadEvents('tp::observed-off')).toEqual([NONE])
    expect(payloadEvents('tp::observed-when')).toEqual([{ input: '{"db":"public"}', output: true }, NONE])
    // what an observer captures is not the function's to keep
    await vi.waitFor(() =>
      expect(reportedItems(socket).find((item) => item.function_id === 'tp::observed-off')).toMatchObject({
        input: { db: 'd' },
      }),
    )
  })

  it.each([
    '1',
    'true',
    'TRUE',
  ])('records nothing and runs no predicate while III_DISABLE_TRACE_PAYLOADS=%s', async (value) => {
    vi.stubEnv('III_DISABLE_TRACE_PAYLOADS', value)
    worker()
    await host('tp::on', { tracePayloads: true })
    const admits = vi.fn(() => true)
    await host('tp::counted', { tracePayloads: admits })
    await routed('tp::on', { db: 'a' })
    await routed('tp::counted', { db: 'a' })
    await expect(local('tp::on', { db: 'a' })).resolves.toEqual({ db: 'a' })
    await expect(local('tp::counted', { db: 'a' })).resolves.toEqual({ db: 'a' })

    expect(payloadEvents('tp::on')).toEqual([NONE, NONE])
    expect(payloadEvents('tp::counted')).toEqual([NONE, NONE])
    expect(admits).not.toHaveBeenCalled()
  })
})

describe('tracePayloads of `fn` and of a function with a marked schema', () => {
  it('applies to a function that `fn` defines, a predicate too', async () => {
    const define = (function_id: string, options: FnOptions) => fn(echo, { ...options, function_id })
    const before = [
      define('tp::fn-off', { tracePayloads: false, description: 'off' }),
      define('tp::fn-when', { tracePayloads: byDb }),
    ]
    try {
      worker()
      // defined while a client exists
      before.push(define('tp::fn-live', { tracePayloads: byDb }))
      for (const id of ['tp::fn-off', 'tp::fn-when', 'tp::fn-live']) {
        socket.deliver(functionRegistered(id, []))
        await settle()
        for (const db of ['public', 'private']) {
          expect((await routed(id, { db })).result).toEqual({ db })
          await expect(local(id, { db })).resolves.toEqual({ db })
        }
      }
      expect(payloadEvents('tp::fn-off')).toEqual([NONE, NONE, NONE, NONE])
      const admitted = { input: '{"db":"public"}', output: true }
      for (const id of ['tp::fn-when', 'tp::fn-live']) {
        expect(payloadEvents(id)).toEqual([admitted, admitted, NONE, NONE])
      }
      const frames = socket.framesOf('registerfunction')
      expect(frames.map((f) => f.id)).toEqual(['tp::fn-off', 'tp::fn-when', 'tp::fn-live'])
      expect(frames.flatMap(Object.keys).filter((key) => /trace/i.test(key))).toEqual([])
    } finally {
      for (const ref of before) ref.unregister()
    }
  })

  it('applies to a function with a marked schema, whose calls always go through the engine', async () => {
    sdk = registerWorker('ws://trace-payloads.test', { otel: { enabled: false }, enableMetricsReporting: false })
    socket = fake.lastSocket()
    socket.open([...fake.ENGINE_FEATURES, 'fx.context.v1', 'fx.function-policy.v1', 'fx.publication.v1'])
    sdk.registerFunction('tp::marked', echo, { request_format: functionRefSchema(), tracePayloads: byDb })
    socket.accept('tp::marked')
    await settle()
    const publication_id = socket.publicationId('tp::marked')
    for (const db of ['public', 'private']) {
      const invocation_id = `marked-${db}`
      socket.deliver({
        ...invokeFunction('tp::marked', { db }, { invocation_id }),
        publication_id,
        fx_context: 'ref-1',
      })
      await settle()
      expect(resultOf(socket, invocation_id)?.result).toEqual({ db })
    }
    expect(payloadEvents('tp::marked')).toEqual([{ input: '{"db":"public"}', output: true }, NONE])
  })

  it('asks a predicate inside the invocation scope: what it calls keeps the limits of the call', async () => {
    const client = registerWorker('ws://trace-payloads.test', {
      otel: { enabled: false },
      enableMetricsReporting: false,
    })
    sdk = client
    socket = fake.lastSocket()
    socket.open([...fake.ENGINE_FEATURES, 'fx.context.v1', 'fx.function-policy.v1', 'fx.publication.v1'])
    const target = vi.fn(echo)
    let called: Promise<unknown> | undefined
    client.registerFunction('tp::target', target)
    client.registerFunction('tp::entry', () => called, {
      tracePayloads: () => {
        void client.call({ function_id: 'other::void', payload: 1, action: { type: 'void' } })
        called = client.call({ function_id: 'tp::target', payload: 2 })
        return true
      },
    })
    socket.accept('tp::target')
    socket.accept('tp::entry')
    await settle()

    const publication_id = socket.publicationId('tp::entry')
    const invocation_id = 'restricted'
    socket.deliver({ ...invokeFunction('tp::entry', {}, { invocation_id }), publication_id, fx_context: 'ref-1' })
    await settle()
    const calls = socket.framesOf('invokefunction').filter((f) => /^(other|tp)::/.test(String(f.function_id)))
    expect(calls.map((f) => f.function_id)).toEqual(['other::void', 'tp::target'])
    for (const call of calls) {
      expect(call).toMatchObject({ fx_context: 'ref-1', caller: { function_id: 'tp::entry', invocation_id } })
    }
    expect(target).not.toHaveBeenCalled()
    // The engine refuses the call: the limit holds for the predicate too.
    const error = { code: 'FX_DENIED', message: 'not permitted' }
    socket.deliver({ type: 'invocationresult', invocation_id: calls[1].invocation_id, error })
    await settle()
    expect(resultOf(socket, invocation_id)?.error).toMatchObject({ code: 'FX_DENIED' })
  })
})

describe('the value of tracePayloads', () => {
  const http = { url: 'https://example.com/invoke' }

  it('is checked where `fn` defines the function, before a client exists', () => {
    const options = { function_id: 'tp::wrong', tracePayloads: 'false' } as unknown as FnOptions
    expect(() => fn(echo, options)).toThrow(TypeError)
    expect(() => fn(echo, options)).toThrow('tracePayloads must be a boolean or a function')
  })

  it('is a boolean or a function: anything else is refused, and nothing is registered', async () => {
    const client = worker()
    for (const wrong of ['false', 'no', '', 0, 1, null, {}, []]) {
      const options = { tracePayloads: wrong } as unknown as RegisterFunctionOptions
      const refused = { name: 'TypeError', message: expect.stringContaining('tracePayloads must be') }
      expect(() => client.registerFunction('tp::wrong', echo, options)).toThrow(expect.objectContaining(refused))
      expect(() => client.registerFunction('tp::wrong', http, options)).toThrow(expect.objectContaining(refused))
      expect(() => fn(echo, { ...options, function_id: 'tp::wrong' })).toThrow(expect.objectContaining(refused))
    }
    await settle()
    expect(socket.framesOf('registerfunction')).toEqual([])
    // `undefined` is no option; the id is free.
    await host('tp::wrong', { tracePayloads: undefined })
    await routed('tp::wrong', { db: 'a' })
    expect(payloadEvents('tp::wrong')).toEqual([{ input: '{"db":"a"}', output: true }])
  })

  it('has no effect on an HTTP function: it runs no handler here, and the engine gets nothing of it', async () => {
    const client = worker()
    const predicate = vi.fn(byDb)
    client.registerFunction('tp::http', http)
    client.registerFunction('tp::http-off', http, { tracePayloads: false })
    client.registerFunction('tp::http-when', http, { tracePayloads: predicate })
    const [plain, ...others] = socket.framesOf('registerfunction')
    expect(others.map((frame) => ({ ...frame, id: plain.id }))).toEqual([plain, plain])
    expect((await routed('tp::http-when', { db: 'public' })).error).toBeDefined()
    expect(predicate).not.toHaveBeenCalled()
    expect(payloadEvents('tp::http-when')).toEqual([])
  })
})

/** Shared vectors every SDK runs (`sdk/fixtures/trace`). */
const ERROR_VECTORS = resolve(__dirname, '../../../../fixtures/trace/error-details.json')
type ErrorCase = {
  note: string
  error: { code: string; message: string }
  expect: {
    status: { error: boolean; description: string }
    exception: Record<string, string>
    output: { json: unknown; ok: boolean }
    caller: { code: string; message: string }
  }
}

describe('traceErrorDetails', () => {
  /** What only the errors of the handlers say. */
  const SECRET = 'hunter2'
  const throws = (error: unknown): RemoteFunctionHandler => {
    return async () => {
      throw error
    }
  }
  const spansOf = (id: string) => exporter.getFinishedSpans().filter((span) => span.name === `execute ${id}`)
  const eventOf = (span: ReadableSpan, name: string) => span.events.find((event) => event.name === name)
  /** Everything of a span an exporter sends. */
  const recorded = ({ name, attributes, events, status }: ReadableSpan) =>
    JSON.stringify({ name, attributes, events, status })

  it.each([
    ['without the option', undefined],
    ['with `true`', { traceErrorDetails: true }],
  ] as const)('records a failed call’s message and stack %s, routed or local', async (_name, options) => {
    worker()
    await host('ted::recorded', options, throws(new TypeError(`bad ${SECRET}`)))
    await routed('ted::recorded', {})
    await expect(local('ted::recorded', {})).rejects.toThrow(SECRET)

    const spans = spansOf('ted::recorded')
    expect(spans).toHaveLength(2)
    for (const span of spans) {
      expect(span.status).toEqual({ code: SpanStatusCode.ERROR, message: `bad ${SECRET}` })
      const attributes = eventOf(span, 'exception')?.attributes
      expect(attributes).toMatchObject({ 'exception.type': 'TypeError', 'exception.message': `bad ${SECRET}` })
      expect(attributes?.['exception.stacktrace']).toContain(SECRET)
      expect(eventOf(span, 'iii.invocation.output')?.attributes?.['iii.payload.json']).toContain(SECRET)
    }
  })

  it.each([
    ['an Error', new TypeError(`bad ${SECRET}`), 'TypeError', 'invocation_failed'],
    [
      'an error with a code',
      new InvocationError({ code: 'BAD', message: SECRET, stacktrace: SECRET, details: { input: SECRET } }),
      'BAD',
      'BAD',
    ],
    ['a string', `bad ${SECRET}`, 'Error', 'invocation_failed'],
    ['an object of its own', { name: SECRET, toString: (): string => SECRET }, 'Error', 'invocation_failed'],
  ])('records only the type of %s with `false`, and the caller gets it whole', async (_name, error, type, code) => {
    worker()
    await host('ted::off', { traceErrorDetails: false }, throws(error))
    const answer = (await routed('ted::off', { db: 'a' })).error as Frame
    expect(answer.code).toBe(code)
    expect(answer.message).toContain(SECRET)
    if (error instanceof Error) expect(answer.stacktrace).toContain(SECRET)
    await expect(local('ted::off', { db: 'a' })).rejects.toMatchObject({
      code,
      message: expect.stringContaining(SECRET),
    })

    const spans = spansOf('ted::off')
    expect(spans).toHaveLength(2)
    for (const span of spans) {
      expect(span.status).toEqual({ code: SpanStatusCode.ERROR, message: '' })
      expect(eventOf(span, 'exception')?.attributes).toEqual({ 'exception.type': type })
      expect(recorded(span)).not.toContain(SECRET)
      // the payloads stay `tracePayloads`' to decide
      expect(eventOf(span, 'iii.invocation.input')?.attributes?.['iii.payload.json']).toBe('{"db":"a"}')
      expect(eventOf(span, 'iii.invocation.output')?.attributes?.['iii.payload.ok']).toBe(false)
    }
  })

  it('records what the shared vectors say with `false`, routed or local', async () => {
    const { cases } = JSON.parse(readFileSync(ERROR_VECTORS, 'utf8')) as { cases: ErrorCase[] }
    expect(cases.length).toBeGreaterThanOrEqual(3)
    worker()
    for (const [n, { note, error, expect: want }] of cases.entries()) {
      const id = `ted::vector-${n}`
      await host(id, { traceErrorDetails: false }, throws(new InvocationError(error)))
      expect((await routed(id, {})).error, note).toMatchObject(want.caller)
      const { code, message } = want.caller
      await expect(local(id, {}), note).rejects.toMatchObject({ code, message: `${code}: ${message}` })

      const spans = spansOf(id)
      expect(spans, note).toHaveLength(2)
      for (const span of spans) {
        expect(span.status.code === SpanStatusCode.ERROR, note).toBe(want.status.error)
        expect(span.status.message ?? '', note).toBe(want.status.description)
        const exceptions = span.events.filter((event) => event.name === 'exception')
        expect(
          exceptions.map((event) => event.attributes),
          note,
        ).toEqual([want.exception])
        const output = eventOf(span, 'iii.invocation.output')?.attributes
        expect(JSON.parse(String(output?.['iii.payload.json'])), note).toEqual(want.output.json)
        expect(output?.['iii.payload.ok'], note).toBe(want.output.ok)
      }
    }
  })

  it('names an error whose fields cannot be read `Error`', () => {
    const unreadable = (): never => {
      throw new Error('unreadable')
    }
    expect(errorType(Object.defineProperty(new TypeError('bad'), 'code', { get: unreadable }))).toBe('Error')
    expect(errorType(new Proxy({}, { getPrototypeOf: unreadable }))).toBe('Error')
    expect(errorType(Object.assign(new Error('bad'), { code: { toString: unreadable } }))).toBe('Error')
  })

  it('names by its code only an SDK error that carries one', () => {
    expect(errorType(new ObserveRejection('ROUTE_CONFLICT', SECRET))).toBe('ROUTE_CONFLICT')
    expect(errorType(new InvocationError({ code: '', message: SECRET }))).toBe('InvocationError')
    // the `code` of any other error is its author's, and can hold any text
    expect(errorType(Object.assign(new TypeError('bad'), { code: SECRET }))).toBe('TypeError')
    expect(errorType(Object.assign(new Error('bad'), { code: new Error(SECRET) }))).toBe('Error')
    expect(errorType(Object.assign(new Error('bad'), { name: { toString: () => SECRET } }))).toBe('Error')
    expect(errorType({ code: SECRET, message: 'bad' })).toBe('Error')
  })

  it('names an error of another realm by its own name', () => {
    expect(errorType(runInNewContext('new TypeError("bad")'))).toBe('TypeError')
  })

  it('applies to a function that `fn` defines', async () => {
    const defined = fn(throws(new Error(`bad ${SECRET}`)), { function_id: 'ted::fn', traceErrorDetails: false })
    try {
      worker()
      socket.deliver(functionRegistered('ted::fn', []))
      await settle()
      expect((await routed('ted::fn', {})).error).toMatchObject({ message: `bad ${SECRET}` })
      await expect(local('ted::fn', {})).rejects.toThrow(SECRET)

      const spans = spansOf('ted::fn')
      expect(spans).toHaveLength(2)
      for (const span of spans) {
        expect(span.status).toEqual({ code: SpanStatusCode.ERROR, message: '' })
        expect(recorded(span)).not.toContain(SECRET)
      }
    } finally {
      defined.unregister()
    }
  })

  it('refuses a value that is not a boolean, and registers nothing', async () => {
    const wrong = ['false', '', 0, null, {}].map(
      (value) => ({ traceErrorDetails: value }) as unknown as RegisterFunctionOptions,
    )
    const refused = expect.objectContaining({
      name: 'TypeError',
      message: expect.stringContaining('traceErrorDetails must be a boolean'),
    })
    // `fn` refuses it before a client exists.
    for (const options of wrong) {
      expect(() => fn(echo, { ...options, function_id: 'ted::wrong' })).toThrow(refused)
    }
    const client = worker()
    for (const options of wrong) {
      expect(() => client.registerFunction('ted::wrong', echo, options)).toThrow(refused)
    }
    // Frames leave in order: the one after them is the only one.
    client.registerFunction('ted::right', echo)
    await vi.waitFor(() => expect(socket.framesOf('registerfunction')).not.toEqual([]))
    expect(socket.framesOf('registerfunction').map((frame) => frame.id)).toEqual(['ted::right'])
  })

  it('applies to the local calls of an observed function, and its observers still get the error', async () => {
    worker()
    await host('ted::observed', { traceErrorDetails: false }, throws(new Error(`bad ${SECRET}`)), [
      observerInfo('o', 't::o', { capture: ['error'] }),
    ])
    await expect(local('ted::observed', {})).rejects.toThrow(SECRET)

    const [span] = spansOf('ted::observed')
    expect(span.status).toEqual({ code: SpanStatusCode.ERROR, message: '' })
    expect(recorded(span)).not.toContain(SECRET)
    await vi.waitFor(() =>
      expect(reportedItems(socket).find((item) => item.function_id === 'ted::observed')).toMatchObject({
        error: { message: `bad ${SECRET}` },
      }),
    )
  })

  it('leaves a call that succeeds alone, and stays off the wire', async () => {
    worker()
    await host('ted::ok', { traceErrorDetails: false })
    expect((await routed('ted::ok', { db: 'a' })).result).toEqual({ db: 'a' })

    const [span] = spansOf('ted::ok')
    expect(span.status.code).toBe(SpanStatusCode.OK)
    expect(payloadEvents('ted::ok')).toEqual([{ input: '{"db":"a"}', output: true }])
    const registration = socket.framesOf('registerfunction').find((f) => f.id === 'ted::ok')
    expect(Object.keys(registration ?? {}).filter((key) => /trace/i.test(key))).toEqual([])
  })

  it.each([
    [undefined, true],
    [{ traceErrorDetails: false }, false],
  ] as const)('logs a failed call nobody waits for, with %o', async (options, quoted) => {
    const logged = vi.spyOn(console, 'error').mockImplementation(() => undefined)
    try {
      worker()
      await host('ted::void', options, throws(new TypeError(`bad ${SECRET}`)))
      socket.deliver(invokeFunction('ted::void', {}, { invocation_id: undefined }))
      await (sdk as IIIClient).call({ function_id: 'ted::void', payload: {}, action: { type: 'void' } })
      const failures = () => {
        const lines = logged.mock.calls.map((args) => args.map(String).join(' '))
        return lines.filter((line) => line.includes('Error invoking function ted::void'))
      }
      await vi.waitFor(() => expect(failures()).toHaveLength(2))
      for (const line of failures()) expect(line.includes(SECRET)).toBe(quoted)
    } finally {
      logged.mockRestore()
    }
  })
})

describe('recordsPayloads', () => {
  it('records the payloads its rule admits: all without one, none when it throws', () => {
    const records = (rule: ((input: unknown) => boolean) | undefined, input: unknown) =>
      recordsPayloads(true, true, rule, input)
    expect(records(undefined, { db: 'private' })).toBe(true)
    expect(records(() => false, { db: 'private' })).toBe(false)
    expect(records(byDb, { db: 'private' })).toBe(false)
    expect(records(byDb, { db: 'public' })).toBe(true)
    expect(
      records(() => {
        throw new Error('a rule that throws')
      }, {}),
    ).toBe(false)
  })

  it('admits a call only on `true`', () => {
    for (const answer of [1, 'yes', {}, [true], null, undefined]) {
      expect(recordsPayloads(true, true, (() => answer) as unknown as (input: unknown) => boolean, {})).toBe(false)
    }
  })

  it('calls no `then` of a thenable that is not a promise', async () => {
    const unhandled = vi.fn()
    process.on('unhandledRejection', unhandled)
    try {
      const then = vi.fn(() => Promise.reject(new Error('a thenable whose then rejects')))
      const thenable = { then }
      expect(recordsPayloads(true, true, (() => thenable) as unknown as (input: unknown) => boolean, {})).toBe(false)
      await new Promise((resolve) => setTimeout(resolve, 10))
      expect(then).not.toHaveBeenCalled()
      expect(unhandled).not.toHaveBeenCalled()
    } finally {
      process.off('unhandledRejection', unhandled)
    }
  })

  it('leaves no rejection unhandled, from a promise of another realm too', async () => {
    const unhandled = vi.fn()
    process.on('unhandledRejection', unhandled)
    try {
      const foreign = runInNewContext('Promise.reject(new Error("a rule of another realm that rejects"))')
      expect(foreign instanceof Promise).toBe(false)
      expect(recordsPayloads(true, true, (() => foreign) as unknown as (input: unknown) => boolean, {})).toBe(false)
      await new Promise((resolve) => setTimeout(resolve, 10))
      expect(unhandled).not.toHaveBeenCalled()
    } finally {
      process.off('unhandledRejection', unhandled)
    }
  })

  it('asks the process and the span first, and runs no rule when either says no', () => {
    const rule = vi.fn(() => true)
    expect(recordsPayloads(true, false, undefined, {})).toBe(false)
    expect(recordsPayloads(false, true, undefined, {})).toBe(false)
    expect(recordsPayloads(true, false, rule, {})).toBe(false)
    expect(recordsPayloads(false, true, rule, {})).toBe(false)
    expect(rule).not.toHaveBeenCalled()
    expect(recordsPayloads(true, true, rule, {})).toBe(true)
    expect(rule).toHaveBeenCalledTimes(1)
  })
})
