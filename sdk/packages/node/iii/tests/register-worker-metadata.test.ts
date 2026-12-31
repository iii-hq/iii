import * as fs from 'node:fs'
import * as os from 'node:os'
import * as path from 'node:path'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { CallAction, registerWorker } from '../src/iii'
import { MessageType } from '../src/iii-types'

type InternalSdk = {
  call: ReturnType<typeof vi.fn>
  registerWorkerMetadata: () => void
}

describe('registerWorkerMetadata — isolation field', () => {
  let previous: string | undefined

  beforeEach(() => {
    previous = process.env.III_ISOLATION
    delete process.env.III_ISOLATION
  })

  afterEach(() => {
    if (previous === undefined) {
      delete process.env.III_ISOLATION
    } else {
      process.env.III_ISOLATION = previous
    }
  })

  it('sets isolation to null when III_ISOLATION is unset', () => {
    const sdk = registerWorker('ws://127.0.0.1:0') as unknown as InternalSdk
    sdk.call = vi.fn()

    sdk.registerWorkerMetadata()

    expect(sdk.call).toHaveBeenCalledOnce()
    const call = sdk.call.mock.calls[0][0]
    expect(call.payload.isolation).toBeNull()
  })

  it('forwards the III_ISOLATION value into the payload', () => {
    process.env.III_ISOLATION = 'kubernetes'
    const sdk = registerWorker('ws://127.0.0.1:0') as unknown as InternalSdk
    sdk.call = vi.fn()

    sdk.registerWorkerMetadata()

    expect(sdk.call).toHaveBeenCalledOnce()
    const call = sdk.call.mock.calls[0][0]
    expect(call.payload.isolation).toBe('kubernetes')
  })

  it('maps empty-string III_ISOLATION to null', () => {
    process.env.III_ISOLATION = ''
    const sdk = registerWorker('ws://127.0.0.1:0') as unknown as InternalSdk
    sdk.call = vi.fn()

    sdk.registerWorkerMetadata()

    expect(sdk.call).toHaveBeenCalledOnce()
    const call = sdk.call.mock.calls[0][0]
    expect(call.payload.isolation).toBeNull()
  })
})

describe('registerWorkerMetadata — worker name', () => {
  let previous: string | undefined

  beforeEach(() => {
    previous = process.env.III_WORKER_NAME
    delete process.env.III_WORKER_NAME
  })

  afterEach(() => {
    if (previous === undefined) {
      delete process.env.III_WORKER_NAME
    } else {
      process.env.III_WORKER_NAME = previous
    }
  })

  it('defaults the name from III_WORKER_NAME when no workerName option is set', () => {
    process.env.III_WORKER_NAME = 'managed-worker'
    const sdk = registerWorker('ws://127.0.0.1:0') as unknown as InternalSdk
    sdk.call = vi.fn()

    sdk.registerWorkerMetadata()

    const call = sdk.call.mock.calls[0][0]
    expect(call.payload.name).toBe('managed-worker')
  })

  it('III_WORKER_NAME wins over an explicit workerName option', () => {
    process.env.III_WORKER_NAME = 'managed-worker'
    const sdk = registerWorker('ws://127.0.0.1:0', {
      workerName: 'explicit-name',
    }) as unknown as InternalSdk
    sdk.call = vi.fn()

    sdk.registerWorkerMetadata()

    const call = sdk.call.mock.calls[0][0]
    expect(call.payload.name).toBe('managed-worker')
  })

  it('uses the explicit workerName when III_WORKER_NAME is unset', () => {
    const sdk = registerWorker('ws://127.0.0.1:0', {
      workerName: 'explicit-name',
    }) as unknown as InternalSdk
    sdk.call = vi.fn()

    sdk.registerWorkerMetadata()

    const call = sdk.call.mock.calls[0][0]
    expect(call.payload.name).toBe('explicit-name')
  })

  it('falls back to hostname:pid when III_WORKER_NAME is unset', () => {
    const sdk = registerWorker('ws://127.0.0.1:0') as unknown as InternalSdk
    sdk.call = vi.fn()

    sdk.registerWorkerMetadata()

    const call = sdk.call.mock.calls[0][0]
    expect(call.payload.name).toBe(`${os.hostname()}:${process.pid}`)
  })

  it('ignores an empty III_WORKER_NAME', () => {
    process.env.III_WORKER_NAME = ''
    const sdk = registerWorker('ws://127.0.0.1:0') as unknown as InternalSdk
    sdk.call = vi.fn()

    sdk.registerWorkerMetadata()

    const call = sdk.call.mock.calls[0][0]
    expect(call.payload.name).toBe(`${os.hostname()}:${process.pid}`)
  })
})

describe('registerWorkerMetadata — project_name auto-detection', () => {
  let tmpDir: string
  let originalCwd: string

  beforeEach(() => {
    originalCwd = process.cwd()
    tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'iii-project-name-'))
    process.chdir(tmpDir)
  })

  afterEach(() => {
    process.chdir(originalCwd)
    fs.rmSync(tmpDir, { recursive: true, force: true })
  })

  it('reads project_name from package.json in cwd', () => {
    fs.writeFileSync(path.join(tmpDir, 'package.json'), JSON.stringify({ name: '@scope/my-app' }))
    const sdk = registerWorker('ws://127.0.0.1:0') as unknown as InternalSdk
    sdk.call = vi.fn()

    sdk.registerWorkerMetadata()

    const call = sdk.call.mock.calls[0][0]
    expect(call.payload.telemetry.project_name).toBe('@scope/my-app')
  })

  it('falls back to cwd basename when package.json is absent', () => {
    const sdk = registerWorker('ws://127.0.0.1:0') as unknown as InternalSdk
    sdk.call = vi.fn()

    sdk.registerWorkerMetadata()

    const call = sdk.call.mock.calls[0][0]
    expect(call.payload.telemetry.project_name).toBe(path.basename(tmpDir))
  })

  it('falls back to cwd basename when package.json has no name field', () => {
    fs.writeFileSync(path.join(tmpDir, 'package.json'), JSON.stringify({ version: '1.0.0' }))
    const sdk = registerWorker('ws://127.0.0.1:0') as unknown as InternalSdk
    sdk.call = vi.fn()

    sdk.registerWorkerMetadata()

    const call = sdk.call.mock.calls[0][0]
    expect(call.payload.telemetry.project_name).toBe(path.basename(tmpDir))
  })

  it('falls back to cwd basename when package.json is malformed', () => {
    fs.writeFileSync(path.join(tmpDir, 'package.json'), '{ not json')
    const sdk = registerWorker('ws://127.0.0.1:0') as unknown as InternalSdk
    sdk.call = vi.fn()

    sdk.registerWorkerMetadata()

    const call = sdk.call.mock.calls[0][0]
    expect(call.payload.telemetry.project_name).toBe(path.basename(tmpDir))
  })

  it('user-provided telemetry.project_name overrides auto-detection', () => {
    fs.writeFileSync(path.join(tmpDir, 'package.json'), JSON.stringify({ name: 'auto-detected' }))
    const sdk = registerWorker('ws://127.0.0.1:0', {
      telemetry: { project_name: 'explicit-override' },
    }) as unknown as InternalSdk
    sdk.call = vi.fn()

    sdk.registerWorkerMetadata()

    const call = sdk.call.mock.calls[0][0]
    expect(call.payload.telemetry.project_name).toBe('explicit-override')
  })
})

describe('registerWorkerMetadata — namespace', () => {
  let previous: string | undefined

  beforeEach(() => {
    previous = process.env.III_NAMESPACE
    delete process.env.III_NAMESPACE
  })

  afterEach(() => {
    if (previous === undefined) {
      delete process.env.III_NAMESPACE
    } else {
      process.env.III_NAMESPACE = previous
    }
  })

  it('forwards the III_NAMESPACE value into the payload', () => {
    process.env.III_NAMESPACE = 'orders'
    const sdk = registerWorker('ws://127.0.0.1:0') as unknown as InternalSdk
    sdk.call = vi.fn()

    sdk.registerWorkerMetadata()

    const call = sdk.call.mock.calls[0][0]
    expect(call.payload.namespace).toBe('orders')
  })

  it('explicit namespace option wins over III_NAMESPACE', () => {
    process.env.III_NAMESPACE = 'orders'
    const sdk = registerWorker('ws://127.0.0.1:0', {
      namespace: 'payments',
    }) as unknown as InternalSdk
    sdk.call = vi.fn()

    sdk.registerWorkerMetadata()

    const call = sdk.call.mock.calls[0][0]
    expect(call.payload.namespace).toBe('payments')
  })

  it('omits namespace when neither option nor III_NAMESPACE is set', () => {
    const sdk = registerWorker('ws://127.0.0.1:0') as unknown as InternalSdk
    sdk.call = vi.fn()

    sdk.registerWorkerMetadata()

    const call = sdk.call.mock.calls[0][0]
    expect('namespace' in call.payload).toBe(false)
  })

  it('ignores an empty III_NAMESPACE', () => {
    process.env.III_NAMESPACE = ''
    const sdk = registerWorker('ws://127.0.0.1:0') as unknown as InternalSdk
    sdk.call = vi.fn()

    sdk.registerWorkerMetadata()

    const call = sdk.call.mock.calls[0][0]
    expect('namespace' in call.payload).toBe(false)
  })
})

describe('call — namespace targeting', () => {
  type CallSdk = {
    call: (req: { function_id: string; payload: unknown; action?: unknown; namespace?: string }) => Promise<unknown>
    messagesToSend: Record<string, unknown>[]
  }

  it('serializes namespace into the InvokeFunction message', () => {
    const sdk = registerWorker('ws://127.0.0.1:0') as unknown as CallSdk

    sdk.call({
      function_id: 'orders::get',
      payload: { id: 1 },
      action: CallAction.Void(),
      namespace: 'orders',
    })

    const invoke = sdk.messagesToSend.find((m) => m.type === MessageType.InvokeFunction)
    expect(invoke?.namespace).toBe('orders')
  })

  it('omits namespace from the InvokeFunction message when not provided', () => {
    const sdk = registerWorker('ws://127.0.0.1:0') as unknown as CallSdk

    sdk.call({
      function_id: 'orders::get',
      payload: { id: 1 },
      action: CallAction.Void(),
    })

    const invoke = sdk.messagesToSend.find((m) => m.type === MessageType.InvokeFunction)
    expect(invoke).toBeDefined()
    expect('namespace' in (invoke as object)).toBe(false)
  })
})

type RejectionVector = {
  name: string
  frame: { owner_worker_id: string }
  fatal: boolean
  refusal: string | null
}
const REJECTIONS: RejectionVector[] = JSON.parse(
  fs.readFileSync(path.resolve(__dirname, '../../../../fixtures/protocol/registration-rejected/vectors.json'), 'utf8'),
).cases

describe('registrationrejected — code decides severity', () => {
  type RejectableSdk = {
    call: (req: { function_id: string; payload: unknown; timeoutMs?: number }) => Promise<unknown>
    onMessage: (data: string) => void
    logError: (message: string, error?: unknown) => void
    getFatalError: () => Error | undefined
    isShuttingDown: boolean
    connectionState: string
  }

  it('WORKER_NAMESPACE_CONFLICT is fatal: rejects pending invocations, stops, no reconnect', async () => {
    const sdk = registerWorker('ws://127.0.0.1:0') as unknown as RejectableSdk

    const pending = sdk.call({ function_id: 'orders::get', payload: {}, timeoutMs: 5000 })

    sdk.onMessage(
      JSON.stringify({
        type: 'registrationrejected',
        code: 'WORKER_NAMESPACE_CONFLICT',
        namespace: 'orders',
        worker_name: 'w1',
        owner_worker_id: 'abc',
      }),
    )

    await expect(pending).rejects.toThrow(/WORKER_NAMESPACE_CONFLICT/)
    expect(sdk.isShuttingDown).toBe(true)
    expect(sdk.connectionState).toBe('failed')

    // A call made afterwards fails with it at once instead of waiting out its timeout.
    const started = Date.now()
    await expect(sdk.call({ function_id: 'orders::get', payload: {}, timeoutMs: 5000 })).rejects.toThrow(
      /WORKER_NAMESPACE_CONFLICT/,
    )
    await expect(
      sdk.call({ function_id: 'orders::get', payload: {}, action: { type: 'void' } } as never),
    ).rejects.toThrow(/WORKER_NAMESPACE_CONFLICT/)
    expect(Date.now() - started).toBeLessThan(1000)
  })

  it.each([
    ['WORKER_NAME_FORBIDDEN', 'use this worker name'],
    ['NAMESPACE_FORBIDDEN', 'use this namespace'],
    ['FORBIDDEN', 'register a worker'],
  ])('%s says what the session may not do and names no owner', async (code, refusal) => {
    const sdk = registerWorker('ws://127.0.0.1:0') as unknown as RejectableSdk
    const errors = vi.spyOn(sdk, 'logError').mockImplementation(() => undefined)
    const pending = sdk.call({ function_id: 'orders::get', payload: {}, timeoutMs: 5000 })

    sdk.onMessage(
      JSON.stringify({
        type: 'registrationrejected',
        code,
        namespace: 'orders',
        worker_name: 'w1',
        owner_worker_id: '',
      }),
    )

    await expect(pending).rejects.toThrow(
      `${code}: registration rejected for worker "w1" in namespace "orders": this session may not ${refusal}`,
    )
    expect(sdk.connectionState).toBe('failed')
    const logged = errors.mock.calls.map((call) => call.join(' ')).join('\n')
    expect(logged).toContain(`this session may not ${refusal}`)
    expect(logged).not.toMatch(/unknown code|owned by/)
  })

  // The vectors every SDK runs (`sdk/fixtures/protocol/registration-rejected`).
  it.each(REJECTIONS)('vector: $name', ({ frame, fatal, refusal }) => {
    const sdk = registerWorker('ws://127.0.0.1:0') as unknown as RejectableSdk
    vi.spyOn(sdk, 'logError').mockImplementation(() => undefined)
    sdk.onMessage(JSON.stringify(frame))

    const message = sdk.getFatalError()?.message
    expect(message !== undefined).toBe(fatal)
    expect(sdk.isShuttingDown).toBe(fatal)
    if (message === undefined) return
    expect(message.includes('owned by')).toBe(frame.owner_worker_id !== '')
    expect(message.includes('this session may not')).toBe(refusal !== null)
    expect(message).toContain(refusal === null ? frame.owner_worker_id : `this session may not ${refusal}`)
  })

  it('FUNCTION_NAMESPACE_CONFLICT is non-fatal: worker keeps serving, no shutdown, no reconnect disable', async () => {
    const sdk = registerWorker('ws://127.0.0.1:0') as unknown as RejectableSdk

    // An in-flight invocation for a *different*, valid function.
    const pending = sdk.call({ function_id: 'orders::list', payload: {}, timeoutMs: 5000 })
    let settled = false
    void pending.then(
      () => {
        settled = true
      },
      () => {
        settled = true
      },
    )

    sdk.onMessage(
      JSON.stringify({
        type: 'registrationrejected',
        code: 'FUNCTION_NAMESPACE_CONFLICT',
        namespace: 'orders',
        function_id: 'orders::get',
        owner_worker_id: 'abc',
      }),
    )

    // Let any queued microtasks/timers flush.
    await Promise.resolve()

    // The worker is still alive: not shutting down (so reconnect stays enabled --
    // scheduleReconnect only bails when isShuttingDown), the connection is not
    // marked failed, and the in-flight invocation for the *other* function is
    // untouched and still serving.
    expect(sdk.isShuttingDown).toBe(false)
    expect(sdk.connectionState).not.toBe('failed')
    expect(settled).toBe(false)
  })
})
