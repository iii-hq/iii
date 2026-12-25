import { utf8ByteLength } from './utils'

// React Native 0.88 declares WebSocket.bufferedAmount but never sets it.
// Nothing tells JS that a send drained. Reserve the browser high-water mark
// for the whole writer, and bound the reader's queue until JS consumes it.
// Count frames too: even an empty send crosses the native bridge.
export const CHANNEL_HIGH_WATER_BYTES = 1024 * 1024
const MAX_FRAMES = 1024

type Payload = string | Uint8Array
const size = (data: Payload) => (typeof data === 'string' ? utf8ByteLength(data) : data.byteLength)

export class NativeChannelBudget {
  private bytes = 0
  private frames = 0

  static forSocket(ws: WebSocket): NativeChannelBudget | undefined {
    if (globalThis.navigator?.product === 'ReactNative' && !Number.isFinite(ws.bufferedAmount)) {
      return new NativeChannelBudget()
    }
  }

  reserve(data: Payload, frames = 1): boolean {
    const bytes = size(data)
    if (this.bytes + bytes > CHANNEL_HIGH_WATER_BYTES || this.frames + frames > MAX_FRAMES) return false
    this.bytes += bytes
    this.frames += frames
    return true
  }

  release(data: Payload): void {
    this.bytes -= size(data)
    this.frames--
  }
}
