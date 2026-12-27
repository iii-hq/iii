import { utf8ByteLength } from './utils'

// React Native 0.88 declares WebSocket.bufferedAmount but never sets it.
// Nothing tells JS that a send drained. Reserve the browser high-water mark
// for the whole writer, and bound the reader's queue until JS consumes it.
// Count frames too: even an empty send crosses the native bridge.
export const CHANNEL_HIGH_WATER_BYTES = 1024 * 1024
const MAX_FRAMES = 1024

/** What a write over the limit fails with. */
export const WRITE_LIMIT_MESSAGE =
  'a React Native stream sends at most 1 MiB or 1,024 frames in total: split the data over several streams, and wait for the receiver to confirm each one'
/** What the reads of a stream over the limit fail with. */
export const READ_LIMIT_MESSAGE =
  'a React Native stream holds at most 1 MiB or 1,024 unread frames: read it as it arrives, or have the sender split the data over several streams'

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
