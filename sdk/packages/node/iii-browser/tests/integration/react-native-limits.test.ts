import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { WebSocket } from 'ws'
import type { InputStream, OutputStream } from '../../src/index'
import { closeWorkers, localDispatchReady, sleep, worker } from './observe-utils'

/**
 * The stream limits of React Native against a real engine (`III_URL`). The
 * socket is `ws`'s without `bufferedAmount`, as React Native's is. One worker
 * goes over a limit, the other one is at the far end of the pipe.
 */
class NativeSocket extends WebSocket {
  constructor(url: string) {
    super(url)
    Object.defineProperty(this, 'bufferedAmount', { value: undefined })
  }
}

const MIB = 1024 * 1024
const RUN = Math.random().toString(16).slice(2, 10)
const fid = (name: string) => `browser-native-limits::${name}-${RUN}`

describe('React Native stream limits through the engine', () => {
  beforeEach(() => {
    vi.stubGlobal('navigator', { product: 'ReactNative' })
    vi.stubGlobal('WebSocket', NativeSocket)
  })
  afterEach(async () => {
    await closeWorkers()
    vi.unstubAllGlobals()
  })

  /** Calls `name` on another worker, which reads the stream to its end or its failure. */
  async function countBytes(name: string, limits?: { bytes: number }) {
    const peer = worker('native-peer', { nativeStreamLimits: limits })
    peer.registerFunction(fid(name), async ({ body }: { body: InputStream }) => {
      let bytes = 0
      try {
        for await (const chunk of body) bytes += chunk.byteLength
        return { bytes, end: 'clean' }
      } catch (error) {
        const { code, reason } = error as { code?: string; reason?: string }
        return { bytes, end: code, reason }
      }
    })
    await localDispatchReady(peer, fid(name))
  }

  it('a writer over the default limit: the other end gets the data before it, then an abort', async () => {
    await countBytes('writer')
    const app = worker('native-app')
    const { input, output } = await app.pipe()
    const call = app.call({ function_id: fid('writer'), payload: { body: input } })
    await output.write(new Uint8Array(MIB))
    await expect(output.write('x')).rejects.toMatchObject({
      code: 'STREAM_CLOSED',
      message: expect.stringContaining('at most 1 MiB or 1,024 frames in total'),
    })
    await expect(call).resolves.toEqual({
      bytes: MIB,
      end: 'STREAM_ABORTED',
      reason: 'channel writer aborted: closed with code 4011',
    })
  })

  it('a reader over its limit: it fails after the frames it holds, and the other end can no longer write', async () => {
    const peer = worker('native-peer')
    peer.registerFunction(fid('reader'), async ({ out }: { out: OutputStream }) => {
      for (let n = 0; n < 500; n++) {
        try {
          await out.send(n)
        } catch (error) {
          return (error as { code?: string }).code
        }
        await sleep(10)
      }
      return 'never stopped'
    })
    await localDispatchReady(peer, fid('reader'))
    const app = worker('native-app', { nativeStreamLimits: { frames: 2 } })
    const { input, output } = await app.pipe()
    const frames = input.frames()
    const first = frames.next()
    const call = app.call({ function_id: fid('reader'), payload: { out: output } })
    expect((await first).value).toEqual({ type: 'text', value: '0' })
    // Nothing reads now: the third unread frame is over the limit.
    await expect(call).resolves.toBe('STREAM_CLOSED')
    expect((await frames.next()).value).toEqual({ type: 'text', value: '1' })
    expect((await frames.next()).value).toEqual({ type: 'text', value: '2' })
    await expect(frames.next()).rejects.toMatchObject({
      code: 'STREAM_ABORTED',
      reason: expect.stringContaining('at most 1 MiB or 2 unread frames'),
    })
  })

  it('raised limits carry a stream over the default to its end', async () => {
    const limits = { bytes: 2 * MIB }
    await countBytes('raised', limits)
    const app = worker('native-app', { nativeStreamLimits: limits })
    const { input, output } = await app.pipe()
    const call = app.call({ function_id: fid('raised'), payload: { body: input } })
    await output.write(new Uint8Array(MIB))
    await output.write(new Uint8Array(MIB / 2))
    await output.close()
    await expect(call).resolves.toEqual({ bytes: 1.5 * MIB, end: 'clean' })
  })
})
