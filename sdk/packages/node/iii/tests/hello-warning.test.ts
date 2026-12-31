import { afterEach, describe, expect, it, vi } from 'vitest'
import { registerWorker } from '../src/iii'

type Internal = {
  onSocketOpen: () => void
  onEngineFeatures: (features: string[]) => void
  shutdown: () => Promise<void>
  logWarn: (message: string) => void
}

let sdk: Internal
afterEach(async () => {
  vi.useRealTimers()
  vi.restoreAllMocks()
  await sdk.shutdown()
})

function makeSdk() {
  sdk = registerWorker('ws://127.0.0.1:0', {
    enableMetricsReporting: false,
    reconnectionConfig: { maxRetries: 0 },
  }) as unknown as Internal
  return sdk
}

describe('engine hello', () => {
  it('warns when the engine hello does not arrive after 10 s', () => {
    vi.useFakeTimers()
    makeSdk()
    const warn = vi.spyOn(sdk, 'logWarn').mockImplementation(() => undefined)
    sdk.onSocketOpen()
    vi.advanceTimersByTime(9_000)
    expect(warn).not.toHaveBeenCalled()
    vi.advanceTimersByTime(2_000)
    expect(warn).toHaveBeenCalledWith(expect.stringContaining('WorkerRegistered'))
  })

  it('does not warn when the hello arrives', () => {
    vi.useFakeTimers()
    makeSdk()
    const warn = vi.spyOn(sdk, 'logWarn').mockImplementation(() => undefined)
    sdk.onSocketOpen()
    sdk.onEngineFeatures([])
    vi.advanceTimersByTime(20_000)
    expect(warn).not.toHaveBeenCalled()
  })
})
