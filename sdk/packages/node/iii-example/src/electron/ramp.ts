import type { InputStream } from 'iii-sdk'

// Keep the stream and its channel ref in main. Pull only on renderer demand.
export function createRamp(start: () => Promise<InputStream>) {
  let stream: InputStream | undefined
  let reader: AsyncIterator<Buffer> | undefined
  let busy = false
  let cancelled = false
  let remaining = 0
  let timer: NodeJS.Timeout | undefined
  let stopping: Promise<void> | undefined

  function cancel() {
    clearTimeout(timer)
    cancelled = true
    const current = stream
    stream = undefined
    reader = undefined
    if (current) {
      stopping = current.cancel().finally(() => {
        stopping = undefined
      })
    }
    return stopping ?? Promise.resolve()
  }

  async function open() {
    if (busy || stream || stopping) throw new Error('Ramp busy')
    busy = true
    cancelled = false
    try {
      stream = await start()
      if (cancelled) throw new Error('Ramp cancelled')
      reader = stream[Symbol.asyncIterator]()
      remaining = 64 * 1024
      timer = setTimeout(() => {
        void cancel().catch(() => {
          // The expired stream has already been detached from IPC.
        })
      }, 30_000)
    } catch (error) {
      await cancel()
      throw error
    } finally {
      busy = false
    }
  }

  async function read() {
    if (!reader || busy) throw new Error('Ramp unavailable')
    busy = true
    try {
      const chunk = await reader.next()
      if (cancelled) throw new Error('Ramp cancelled')
      if (chunk.done) {
        await cancel()
        return null
      }
      remaining -= chunk.value.byteLength
      if (chunk.value.byteLength > 16 * 1024 || remaining < 0) throw new Error('Ramp too large')
      // Copy just the view. A Buffer's backing slab may contain unrelated data.
      return Uint8Array.from(chunk.value)
    } catch (error) {
      await cancel()
      throw error
    } finally {
      busy = false
    }
  }

  return { open, read, cancel }
}
