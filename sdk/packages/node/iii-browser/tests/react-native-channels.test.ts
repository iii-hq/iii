import { afterEach, beforeEach, describe, expect, it, onTestFinished, vi } from 'vitest'
import { InputStream, inputFromRef, outputDone, outputFromRef, pumpStream } from '../src/call-streams'
import { ABORT_CLOSE_CODE, closeReason } from '../src/channels'
import { type InitOptions, registerWorker } from '../src/index'
import { FakeSocket, lastSocket, settle } from './observe-fake-engine'

const binding = { wsBase: 'wss://example.test' }
const ref = { channel_id: 'channel', access_key: 'sample' }
const output = () => outputFromRef({ ...ref, direction: 'write' }, binding)
const input = () => inputFromRef({ ...ref, direction: 'read' }, binding)
const limit = 1024 * 1024
const writeLimit =
  'a React Native stream sends at most 1 MiB or 1,024 frames in total: split the data over several streams, and wait for the receiver to confirm each one'
const readLimit =
  'a React Native stream holds at most 1 MiB or 1,024 unread frames: read it as it arrives, or have the sender split the data over several streams'

// React Native 0.88 declares bufferedAmount but never assigns to it.
class NativeSocket extends FakeSocket {
  constructor(url: string) {
    super(url)
    Reflect.deleteProperty(this, 'bufferedAmount')
    queueMicrotask(() => this.simulateOpen())
  }
}

function connect(nativeStreamLimits: InitOptions['nativeStreamLimits']) {
  const worker = registerWorker(binding.wsBase, { nativeStreamLimits })
  onTestFinished(() => worker.shutdown())
  return worker
}

async function workerPipe(nativeStreamLimits: InitOptions['nativeStreamLimits']) {
  const worker = connect(nativeStreamLimits)
  const control = lastSocket()
  await settle()
  const pipe = worker.pipe()
  const create = control.framesOf('invokefunction').find((frame) => frame.function_id === 'engine::channels::create')
  control.deliver({
    type: 'invocationresult',
    invocation_id: create?.invocation_id,
    result: { reader: { ...ref, direction: 'read' }, writer: { ...ref, direction: 'write' } },
  })
  return pipe
}

describe('React Native channel limits', () => {
  beforeEach(() => {
    vi.stubGlobal('navigator', { product: 'ReactNative' })
    vi.stubGlobal('WebSocket', NativeSocket)
  })
  afterEach(() => vi.unstubAllGlobals())

  it.each(['bytes', 'frames'])('refuses invalid %s when registering the worker', (field) => {
    for (const value of [0, -1, 1.5, NaN, Infinity, Number.MAX_SAFE_INTEGER + 1, '2', null]) {
      expect(() => connect({ [field]: value })).toThrow(
        `options.nativeStreamLimits.${field} must be a positive safe integer`,
      )
    }
  })

  it('refuses an unknown key of the limits object', () => {
    // @ts-expect-error JavaScript callers can misspell a key.
    expect(() => connect({ maxBytes: 4 })).toThrow(
      'options.nativeStreamLimits has an unknown key "maxBytes": use bytes or frames',
    )
  })

  it('refuses a number in place of the limits object', () => {
    // @ts-expect-error JavaScript callers can pass a number.
    expect(() => connect(2)).toThrow('options.nativeStreamLimits must be an object with optional bytes and frames')
  })

  it.each([
    { limits: { bytes: 2 }, label: '2 bytes or 1,024 frames' },
    { limits: { frames: 1 }, label: '1 MiB or 1 frame' },
  ])('limits all writes to $label', async ({ limits, label }) => {
    const { output } = await workerPipe(limits)
    await output.write('é')
    const message = writeLimit.replace('1 MiB or 1,024 frames', label)
    await expect(output.write('x')).rejects.toMatchObject({ message: `STREAM_CLOSED: ${message}` })
    await expect(outputDone(output)).rejects.toMatchObject({ code: 'STREAM_ABORTED', reason: message })
    await settle()
    expect(lastSocket().closeReason).toBe(closeReason(message))
    lastSocket().simulateClose(ABORT_CLOSE_CODE)
  })

  it.each([
    { limits: { bytes: 2 }, label: '2 bytes or 1,024 unread frames' },
    { limits: { frames: 1 }, label: '1 MiB or 1 unread frame' },
  ])('limits the reader queue to $label', async ({ limits, label }) => {
    const { input } = await workerPipe(limits)
    const reader = input.frames()
    const first = reader.next()
    await settle()
    const ws = lastSocket()
    ws.simulateMessage('first')
    await first
    ws.simulateMessage('é')
    await reader.next()
    ws.simulateMessage('é')
    ws.simulateMessage('x')
    const reason = readLimit.replace('1 MiB or 1,024 unread frames', label)
    expect(ws.closeReason).toBe(closeReason(reason))
    expect((await reader.next()).value.value).toBe('é')
    await expect(reader.next()).rejects.toMatchObject({ code: 'STREAM_ABORTED', reason })
  })

  it('keeps larger transfers local to the worker that raised its limits', async () => {
    const larger = await workerPipe({ bytes: limit + 1, frames: 17 })
    const smaller = await workerPipe({ frames: 17 })
    const payload = new Uint8Array(limit + 1)
    await larger.output.write(payload)
    expect(lastSocket().sentRaw).toHaveLength(17)
    lastSocket().simulateClose()
    await expect(smaller.output.write(payload)).rejects.toThrow('1 MiB or 17 frames')
    await settle()
    lastSocket().simulateClose(ABORT_CLOSE_CODE)
  })

  it.each(['Gecko', 'ReactNative'])('ignores native limits on a draining %s socket', async (product) => {
    const limits = { bytes: 1, frames: 1 }
    const native = await workerPipe(limits)
    await expect(native.output.write('ab')).rejects.toThrow('1 byte or 1 frame')
    await settle()
    lastSocket().simulateClose(ABORT_CLOSE_CODE)

    class BrowserSocket extends FakeSocket {
      constructor(url: string) {
        super(url)
        this.bufferedAmount = limit / 2
        queueMicrotask(() => this.simulateOpen())
      }
    }
    vi.stubGlobal('navigator', { product })
    vi.stubGlobal('WebSocket', BrowserSocket)
    const browser = await workerPipe(limits)
    await browser.output.write('ab')
    await browser.output.write('cd')
    expect(lastSocket().sentRaw).toHaveLength(2)
    lastSocket().simulateClose()
    const reader = browser.input.frames()
    const first = reader.next()
    await settle()
    const ws = lastSocket()
    ws.simulateMessage('first')
    await first
    ws.simulateMessage('ab')
    ws.simulateMessage('cd')
    ws.simulateClose()
    expect((await reader.next()).value.value).toBe('ab')
    expect((await reader.next()).value.value).toBe('cd')
    expect((await reader.next()).done).toBe(true)
  })

  it('rejects excess submissions before the handshake and aborts after the admitted prefix', async () => {
    class ConnectingSocket extends FakeSocket {
      constructor(url: string) {
        super(url)
        Reflect.deleteProperty(this, 'bufferedAmount')
      }
    }
    vi.stubGlobal('WebSocket', ConnectingSocket)
    const out = output()
    const backing = new Uint8Array(limit * 2)
    const prefix = backing.subarray(0, limit - 4)
    prefix[0] = 7
    const writes = [out.write(prefix), out.send('é')]
    prefix[0] = 9
    const refused = [out.write('x'), out.send('late'), out.write('')].map((write) => write.catch((error) => error.code))
    const closed = out.close()
    await settle()
    const ws = lastSocket()
    expect(ws.sentRaw).toHaveLength(0)
    expect(await Promise.race([Promise.all(refused), settle()])).toEqual(Array(3).fill('STREAM_CLOSED'))

    ws.simulateOpen()
    await Promise.all(writes)
    await settle()
    expect(ws.sentRaw).toHaveLength(17)
    expect(new Uint8Array(ws.sentRaw[0] as ArrayBuffer)[0]).toBe(7)
    expect(ws.sentRaw[16]).toBe('"é"')
    expect(ws.closeCode).toBe(ABORT_CLOSE_CODE)
    ws.simulateClose(ABORT_CLOSE_CODE)
    await expect(closed).rejects.toMatchObject({ code: 'STREAM_CLOSED' })
    await expect(outputDone(out)).rejects.toMatchObject({ code: 'STREAM_ABORTED' })
  })

  it('counts split frames once and bounds pumped sources too', async () => {
    const out = output()
    const prefix = Array.from({ length: 1022 }, () => out.write(''))
    const split = out.write(new Uint8Array(65537))
    await expect(out.send(null)).rejects.toMatchObject({ code: 'STREAM_CLOSED' })
    await Promise.all([...prefix, split])
    await settle()
    expect(lastSocket().sentRaw).toHaveLength(1024)
    expect(lastSocket().closeCode).toBe(ABORT_CLOSE_CODE)
    lastSocket().simulateClose(ABORT_CLOSE_CODE)

    const pump = pumpStream(InputStream.from([new Uint8Array(limit), 'extra']), output())
    await expect(pump).rejects.toMatchObject({ code: 'STREAM_CLOSED' })
    await settle()
    expect(lastSocket().sentRaw).toHaveLength(16)
    expect(lastSocket().closeCode).toBe(ABORT_CLOSE_CODE)
    lastSocket().simulateClose(ABORT_CLOSE_CODE)
  })

  it.each([
    'call input',
    'handler result',
    'handler result with custom limits',
    'reader departure',
    'reader departure at limit',
    'stalled cancellation',
  ])('reports only local pump overflow for %s', async (path) => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => undefined)
    const custom = path === 'handler result with custom limits'
    const worker = registerWorker(binding.wsBase, custom ? { nativeStreamLimits: { frames: 1 } } : undefined)
    const control = lastSocket()
    let release!: () => void
    const resume = new Promise<void>((resolve) => {
      release = resolve
    })
    const readerLeft = path.startsWith('reader departure')
    let finishCleanup!: () => void
    const cleanup = new Promise<void>((resolve) => {
      finishCleanup = resolve
    })
    const cancel = vi.fn(async () => {
      if (path === 'stalled cancellation') {
        await cleanup
        throw new Error('late cleanup failure')
      }
    })
    async function* source() {
      try {
        yield new Uint8Array(custom || path === 'reader departure' ? 1 : limit)
        await resume
        yield 'payload'
      } finally {
        await cancel()
      }
    }

    try {
      await settle()
      const body = InputStream.from(source())
      let call: Promise<unknown> | undefined
      if (path.startsWith('handler result')) {
        worker.registerFunction('files::read', async () => ({ body }))
        control.deliver({ type: 'invokefunction', invocation_id: 'read', function_id: 'files::read', data: {} })
      } else {
        call = worker.call({ function_id: 'files::save', payload: { body } })
      }
      await settle()
      const invoke = (id: string) => control.framesOf('invokefunction').find((f) => f.function_id === id)
      control.deliver({
        type: 'invocationresult',
        invocation_id: invoke('engine::channels::create')?.invocation_id,
        result: { reader: { ...ref, direction: 'read' }, writer: { ...ref, direction: 'write' } },
      })
      await settle()
      const channel = lastSocket()
      expect(channel).not.toBe(control)
      if (call) {
        control.deliver({ type: 'invocationresult', invocation_id: invoke('files::save')?.invocation_id, result: 'ok' })
        await expect(call).resolves.toBe('ok')
      } else {
        expect(control.framesOf('invocationresult')).toHaveLength(1)
      }
      if (readerLeft) channel.simulateClose()
      release()
      await settle()
      expect(cancel).toHaveBeenCalledOnce()
      if (readerLeft) {
        expect(warn).not.toHaveBeenCalled()
      } else {
        expect(channel.closeCode).toBe(ABORT_CLOSE_CODE)
        channel.simulateClose(ABORT_CLOSE_CODE)
        const message = custom ? writeLimit.replace('1,024 frames', '1 frame') : writeLimit
        expect(warn).toHaveBeenCalledExactlyOnceWith(`[iii] STREAM_CLOSED: ${message}`)
      }
    } finally {
      release()
      finishCleanup()
      await settle()
      warn.mockRestore()
      await worker.shutdown()
    }
  })

  it('preserves the reader departure on a direct write and close at the limit', async () => {
    const out = output()
    await out.write(new Uint8Array(limit))
    lastSocket().simulateClose()
    const failure = { code: 'STREAM_CLOSED', message: expect.stringContaining('reader closed') }
    await expect(out.send('extra')).rejects.toMatchObject(failure)
    await expect(out.close()).rejects.toMatchObject(failure)
  })

  it('aborts before exceeding the unconfirmed byte limit, including UTF-8 JSON', async () => {
    const out = output()
    await out.write(new Uint8Array(limit - 4))
    await out.send('é')
    const ws = lastSocket()
    expect(ws.sentRaw).toHaveLength(17)
    await expect(out.write('x')).rejects.toMatchObject({ code: 'STREAM_CLOSED' })
    await settle()
    expect(ws.sentRaw).toHaveLength(17)
    expect(ws.closeCode).toBe(ABORT_CLOSE_CODE)
    ws.simulateClose(ABORT_CLOSE_CODE)
    await expect(out.close()).rejects.toMatchObject({ code: 'STREAM_CLOSED' })
  })

  it('does not send a prefix of an oversized first write', async () => {
    const out = output()
    const failure = { code: 'STREAM_CLOSED', message: expect.stringContaining(writeLimit) }
    await expect(out.write(new Uint8Array(limit + 1))).rejects.toMatchObject(failure)
    await expect(outputDone(out)).rejects.toMatchObject({ code: 'STREAM_ABORTED', reason: writeLimit })
    await settle()
    expect(lastSocket().sentRaw).toHaveLength(0)
    expect(lastSocket().closeCode).toBe(ABORT_CLOSE_CODE)
    expect(lastSocket().closeReason).toBe(closeReason(writeLimit))
    lastSocket().simulateClose(ABORT_CLOSE_CODE)
  })

  it('bounds tiny frames even when they carry no bytes', async () => {
    const out = output()
    for (let i = 0; i < 1024; i++) await out.write('')
    await expect(out.write('')).rejects.toMatchObject({ code: 'STREAM_CLOSED' })
    expect(lastSocket().sentRaw).toHaveLength(1024)
    lastSocket().simulateClose(ABORT_CLOSE_CODE)
  })

  it('returns queue capacity as a slow reader consumes frames', async () => {
    const stream = input()
    const reader = stream[Symbol.asyncIterator]()
    const first = reader.next()
    await settle()
    const ws = lastSocket()
    ws.simulateMessage(new Uint8Array([1]).buffer)
    ws.simulateMessage(new ArrayBuffer(limit))
    expect((await first).value).toEqual(new Uint8Array([1]))
    expect((await reader.next()).value.byteLength).toBe(limit)
    ws.simulateMessage(new ArrayBuffer(limit))
    ws.simulateClose()
    expect((await reader.next()).value.byteLength).toBe(limit)
    expect((await reader.next()).done).toBe(true)
  })

  it('stops a stalled reader and surfaces overflow after queued frames, even on a late clean close', async () => {
    const reader = input().frames()
    const first = reader.next()
    await settle()
    const ws = lastSocket()
    ws.simulateMessage('first')
    await first
    ws.simulateMessage(new ArrayBuffer(limit - 1))
    ws.simulateMessage('é')
    ws.simulateMessage('late')
    ws.simulateClose()
    expect(ws.closeCode).toBe(ABORT_CLOSE_CODE)
    // A socket refuses a reason over 123 bytes, and would stay open.
    expect(ws.closeReason).toBe(closeReason(readLimit))
    expect((await reader.next()).value.type).toBe('binary')
    await expect(reader.next()).rejects.toMatchObject({ code: 'STREAM_ABORTED', reason: readLimit })
  })
})
