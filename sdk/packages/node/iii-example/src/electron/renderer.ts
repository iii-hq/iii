declare const palette: import('./preload').Palette

const result = document.querySelector('output#result') as HTMLOutputElement
const observed = document.querySelector('output#observed') as HTMLOutputElement
const ramp = document.querySelector('button#ramp') as HTMLButtonElement
const cancel = document.querySelector('button#cancel') as HTMLButtonElement

const unsubscribe = palette.onSample((shade) => {
  observed.value = shade
})
window.addEventListener('pagehide', unsubscribe, { once: true })

document.querySelector('#sample')?.addEventListener('click', async () => {
  try {
    result.value = await palette.sample('background')
  } catch {
    result.value = 'Sample unavailable. Check the engine connection and retry.'
  }
})

cancel.onclick = () => {
  void palette.cancelRamp().catch(() => {
    result.value = 'Could not cancel the ramp.'
  })
}
ramp.onclick = async () => {
  ramp.disabled = true
  cancel.disabled = false
  try {
    await palette.openRamp()
    let bytes = 0
    for (;;) {
      const chunk = await palette.readRamp()
      if (chunk === null) break
      bytes += chunk.byteLength
      result.value = `${bytes} bytes`
    }
  } catch {
    result.value = 'Ramp cancelled or unavailable.'
  } finally {
    cancel.disabled = true
    ramp.disabled = false
  }
}
