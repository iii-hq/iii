import { utf8ByteLength } from './utils'

// React Native 0.88 declares WebSocket.bufferedAmount but never sets it.
// Nothing tells JS that a send drained. Bound the whole writer and the
// reader's queue until JS consumes it. Even empty frames cross the bridge.
export const CHANNEL_HIGH_WATER_BYTES = 1024 * 1024
export type NativeStreamLimits = { readonly bytes: number; readonly frames: number }
const DEFAULT_LIMITS: NativeStreamLimits = { bytes: CHANNEL_HIGH_WATER_BYTES, frames: 1024 }

export function resolveNativeStreamLimits(options: Partial<NativeStreamLimits> = {}): NativeStreamLimits {
  if (!options || typeof options !== 'object' || Array.isArray(options)) {
    throw new Error('options.nativeStreamLimits must be an object with optional bytes and frames')
  }
  const unknown = Object.keys(options).find((key) => key !== 'bytes' && key !== 'frames')
  if (unknown !== undefined) {
    throw new Error(`options.nativeStreamLimits has an unknown key "${unknown}": use bytes or frames`)
  }
  const { bytes = DEFAULT_LIMITS.bytes, frames = DEFAULT_LIMITS.frames } = options
  if (!Number.isSafeInteger(bytes) || bytes < 1) {
    throw new Error('options.nativeStreamLimits.bytes must be a positive safe integer')
  }
  if (!Number.isSafeInteger(frames) || frames < 1) {
    throw new Error('options.nativeStreamLimits.frames must be a positive safe integer')
  }
  return { bytes, frames }
}

function byteLimit(bytes: number): string {
  if (bytes === DEFAULT_LIMITS.bytes) return '1 MiB'
  return bytes === 1 ? '1 byte' : `${bytes} bytes`
}

function limitText({ bytes, frames }: NativeStreamLimits, side: 'read' | 'write'): string {
  const count = frames === DEFAULT_LIMITS.frames ? '1,024' : String(frames)
  const unit = frames === 1 ? 'frame' : 'frames'
  return `${byteLimit(bytes)} or ${count} ${side === 'read' ? 'unread ' : ''}${unit}`
}

export function writeLimitMessage(limits = DEFAULT_LIMITS): string {
  return `a React Native stream sends at most ${limitText(limits, 'write')} in total: split the data over several streams, and wait for the receiver to confirm each one`
}

export function readLimitMessage(limits = DEFAULT_LIMITS): string {
  return `a React Native stream holds at most ${limitText(limits, 'read')}: read it as it arrives, or have the sender split the data over several streams`
}

type Payload = string | Uint8Array
const size = (data: Payload) => (typeof data === 'string' ? utf8ByteLength(data) : data.byteLength)

export class NativeChannelBudget {
  private bytes = 0
  private frames = 0

  private constructor(private readonly limits: NativeStreamLimits) {}

  static forSocket(ws: WebSocket, limits = DEFAULT_LIMITS): NativeChannelBudget | undefined {
    if (globalThis.navigator?.product === 'ReactNative' && !Number.isFinite(ws.bufferedAmount)) {
      return new NativeChannelBudget(limits)
    }
  }

  reserve(data: Payload, frames = 1): boolean {
    const bytes = size(data)
    if (this.bytes + bytes > this.limits.bytes || this.frames + frames > this.limits.frames) return false
    this.bytes += bytes
    this.frames += frames
    return true
  }

  release(data: Payload): void {
    this.bytes -= size(data)
    this.frames--
  }
}
