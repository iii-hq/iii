import { join } from 'node:path'
import { pathToFileURL } from 'node:url'
import { BrowserWindow, type IpcMainInvokeEvent, nativeTheme } from 'electron'
import type { IIIClient } from 'iii-sdk'
import { startPalette } from './worker'

const page = pathToFileURL(join(__dirname, '../index.html')).href

export function createWindow(iii: IIIClient, show = true) {
  const window = new BrowserWindow({
    show,
    webPreferences: {
      preload: join(__dirname, 'preload.js'),
      contextIsolation: true,
      sandbox: true,
      nodeIntegration: false,
    },
  })
  const contents = window.webContents
  const ipc = contents.ipc
  contents.setWindowOpenHandler(() => ({ action: 'deny' }))
  contents.on('will-frame-navigate', (event) => event.preventDefault())

  let closing: Promise<void> | undefined
  const trusted = () => !closing && !contents.isDestroyed() && contents.mainFrame.url === page
  const palette = startPalette(
    iii,
    () => nativeTheme.shouldUseDarkColors,
    (value) => {
      if (trusted()) contents.mainFrame.send('palette:sampled', value)
    },
  )

  const channels: string[] = []
  function handle(channel: string, count: number, run: (value: unknown) => Promise<unknown>) {
    channels.push(channel)
    ipc.handle(channel, async (event: IpcMainInvokeEvent, ...args: unknown[]) => {
      try {
        if (
          trusted() &&
          event.sender === contents &&
          event.senderFrame === contents.mainFrame &&
          args.length === count
        ) {
          return await run(args[0])
        }
      } catch {
        // Electron serializes thrown error messages. Keep SDK errors in main.
      }
      throw new Error('Palette request failed')
    })
  }
  handle('palette:sample', 1, palette.sample)
  handle('palette:open', 0, palette.download.open)
  handle('palette:read', 0, palette.download.read)
  handle('palette:cancel', 0, palette.download.cancel)

  function close() {
    if (!closing) {
      for (const channel of channels) {
        ipc.removeHandler(channel)
      }
      closing = palette.close()
    }
    return closing
  }

  // One worker per document. Reload or renderer loss ends the session too.
  let initial = true
  contents.on('did-start-navigation', (event) => {
    if (!event.isMainFrame) return
    if (!initial) {
      void close()
      setImmediate(() => {
        if (!window.isDestroyed()) window.destroy()
      })
    }
    initial = false
  })
  contents.once('render-process-gone', () => window.destroy())
  window.once('closed', close)
  return { window, loaded: window.loadURL(page), close }
}
