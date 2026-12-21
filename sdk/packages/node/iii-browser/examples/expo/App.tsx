import { getRandomValues, randomUUID } from 'expo-crypto'
import { EngineFunctions, EngineSources, registerWorker } from 'iii-browser-sdk'
import { useEffect, useState } from 'react'
import { AppState, Text, View } from 'react-native'
import { foregroundWorker } from './foreground'

// The SDK uses Web Crypto for invocation and observation IDs.
if (!globalThis.crypto) Object.defineProperty(globalThis, 'crypto', { value: {}, configurable: true })
if (!globalThis.crypto.getRandomValues) Object.assign(globalThis.crypto, { getRandomValues })

const url = 'wss://example.invalid'

export default function App() {
  const [status, setStatus] = useState('Connecting…')
  const [observation, setObservation] = useState('unavailable')
  useEffect(
    () =>
      foregroundWorker(
        AppState,
        () => registerWorker(url),
        (worker, signal) => {
          const target = `mobile::refresh-${randomUUID()}`
          let connected = false
          let revision = 0
          async function refresh() {
            if (signal.aborted || !connected) return
            const current = ++revision
            try {
              const { functions } = await worker.call<object, { functions: unknown[] }>({
                function_id: EngineFunctions.LIST_FUNCTIONS,
                payload: {},
              })
              if (!signal.aborted && current === revision) setStatus(`${functions.length} functions available`)
            } catch {
              if (!signal.aborted && current === revision) setStatus('Could not load functions')
            }
          }
          worker.registerFunction(target, refresh)
          const observer = worker.observe(EngineSources.FUNCTIONS_CHANGED, target)
          const unsubscribe = observer.onStateChange((state) => {
            if (signal.aborted || !connected) return
            setObservation(state)
            // Include changes between the connection snapshot and observer activation.
            if (state === 'active') void refresh()
          })
          const off = worker.addConnectionStateListener((state) => {
            connected = state === 'connected'
            // Replay can retain the same observer state without another notification.
            setObservation(connected ? observer.state : 'unavailable')
            if (connected) {
              setStatus('Refreshing…')
              void refresh()
            } else {
              revision++
              setStatus(state)
            }
          })
          signal.addEventListener('abort', () => {
            off()
            unsubscribe()
            void observer.dispose()
          })
        },
      ),
    [],
  )
  return (
    <View style={{ flex: 1, justifyContent: 'center', alignItems: 'center' }}>
      <Text>{status}</Text>
      <Text>Updates {observation}</Text>
    </View>
  )
}
