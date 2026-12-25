type State = {
  currentState: string | null | undefined
  addEventListener(event: 'change', listener: (state: string) => void): { remove(): void }
}

/** Use as the body of a React effect. The worker owns ordinary network retries. */
export function foregroundWorker<Worker extends { shutdown(): Promise<void> }>(
  appState: State,
  connect: () => Worker,
  setup: (worker: Worker, signal: AbortSignal) => void,
): () => void {
  let stop: (() => void) | undefined
  let disposed = false

  function change(state: string | null | undefined) {
    if (disposed) return
    if (state === 'background') {
      stop?.()
      stop = undefined
    }
    // iOS also reports inactive for temporary interruptions such as Control Center.
    if (state !== 'active' || stop) return
    const worker = connect()
    const controller = new AbortController()
    stop = () => {
      try {
        controller.abort()
      } finally {
        void worker.shutdown()
      }
    }
    try {
      setup(worker, controller.signal)
    } catch (error) {
      stop()
      stop = undefined
      throw error
    }
  }

  change(appState.currentState)
  const subscription = appState.addEventListener('change', change)
  return () => {
    disposed = true
    subscription.remove()
    stop?.()
    stop = undefined
  }
}
