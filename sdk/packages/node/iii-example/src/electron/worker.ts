import { type IIIClient, InputStream, type Observed, type ObserverHandle } from 'iii-sdk'
import type { Shade, Swatch } from './preload'
import { createRamp } from './ramp'

function swatch(value: unknown): Swatch {
  if (value !== 'background' && value !== 'foreground') throw new Error('Invalid swatch')
  return value
}

function shade(value: unknown): Shade {
  if (value !== 'black' && value !== 'white') throw new Error('Invalid shade')
  return value
}

// A short, deterministic binary export. Each row holds 256 grayscale samples.
async function* rows() {
  for (let row = 0; row < 256; row++) yield Buffer.alloc(256, row)
}

export function startPalette(iii: IIIClient, dark: () => boolean, notify: (value: Shade) => void) {
  let closed = false
  let sampling = false
  const device = iii.registerFunction('palette::sample', (input: unknown) => {
    if (closed) throw new Error('Window closed')
    return (swatch(input) === 'background') === dark() ? 'black' : 'white'
  })
  const ramp = iii.registerFunction('palette::ramp', () => ({ body: rows() }))
  const target = iii.registerFunction('palette::sampled', (event: Observed) => {
    const activation = iii.currentInvocation()?.activation
    if (closed || activation?.observer_id !== observer.id || event.observer_id !== observer.id) return
    if (event.function_id === device.id && event.status === 'success') notify(shade(event.output))
  })
  const observer: ObserverHandle = iii.observe({ function_id: device.id, capture: ['output'] }, target.id)

  function checkReady() {
    if (closed || iii.getConnectionState() !== 'connected' || observer.state !== 'active') {
      throw new Error('Palette unavailable')
    }
  }

  const download = createRamp(async () => {
    checkReady()
    const result = await iii.call<null, { body: InputStream }>({
      function_id: ramp.id,
      payload: null,
      dispatch: 'remote',
      timeoutMs: 5000,
    })
    if (!(result.body instanceof InputStream)) throw new Error('Missing ramp')
    return result.body
  })

  async function sample(input: unknown) {
    checkReady()
    if (sampling) throw new Error('Sample busy')
    sampling = true
    try {
      // Route back through the engine to exercise the registered device callback.
      const result = await iii.call<Swatch, unknown>({
        function_id: device.id,
        payload: swatch(input),
        dispatch: 'remote',
        timeoutMs: 5000,
      })
      checkReady()
      return shade(result)
    } finally {
      sampling = false
    }
  }

  async function close() {
    if (closed) return
    closed = true
    try {
      await Promise.allSettled([download.cancel(), observer.dispose()])
      target.unregister()
      ramp.unregister()
      device.unregister()
    } finally {
      await iii.shutdown()
    }
  }

  return { sample, download, close }
}
