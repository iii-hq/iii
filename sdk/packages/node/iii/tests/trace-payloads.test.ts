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
import type { IIIClient, RegisterFunctionOptions, RemoteFunctionHandler } from '../src/types'
import type { Frame } from './observe-fake-engine'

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
vi.resetModules()
const fake = await import('./observe-fake-engine')
const { InvocationError, registerWorker } = await import('../src/index')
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
    ['an error with a code', new InvocationError({ code: 'BAD', message: SECRET, stacktrace: SECRET }), 'BAD', 'BAD'],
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

  it('names an error whose fields cannot be read `Error`', () => {
    const unreadable = (): never => {
      throw new Error('unreadable')
    }
    expect(errorType(Object.defineProperty(new TypeError('bad'), 'code', { get: unreadable }))).toBe('Error')
    expect(errorType(new Proxy({}, { getPrototypeOf: unreadable }))).toBe('Error')
    expect(errorType(Object.assign(new Error('bad'), { code: { toString: unreadable } }))).toBe('Error')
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
      await settle()

      const lines = logged.mock.calls.map((args) => args.map(String).join(' '))
      const failures = lines.filter((line) => line.includes('Error invoking function ted::void'))
      expect(failures).toHaveLength(2)
      for (const line of failures) expect(line.includes(SECRET)).toBe(quoted)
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
