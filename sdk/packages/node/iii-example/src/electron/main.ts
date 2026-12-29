import { app } from 'electron'
import { registerWorker } from 'iii-sdk'
import { createWindow } from './window'

async function main() {
  await app.whenReady()
  const iii = registerWorker(undefined, { workerName: 'electron-palette' })
  let session: ReturnType<typeof createWindow>
  try {
    session = createWindow(iii)
  } catch (error) {
    await iii.shutdown()
    throw error
  }
  app.on('window-all-closed', () => app.quit())
  app.on('before-quit', (event) => {
    event.preventDefault()
    session.close().then(
      () => app.exit(0),
      () => app.exit(1),
    )
  })
  try {
    await session.loaded
  } catch {
    await session.close()
    app.exit(1)
  }
}

main().catch(() => app.exit(1))
