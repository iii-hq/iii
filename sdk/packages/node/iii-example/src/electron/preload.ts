import { contextBridge, ipcRenderer } from 'electron'

export type Swatch = 'background' | 'foreground'
export type Shade = 'black' | 'white'

export interface Palette {
  sample(swatch: Swatch): Promise<Shade>
  onSample(listener: (shade: Shade) => void): () => void
  openRamp(): Promise<void>
  readRamp(): Promise<Uint8Array | null>
  cancelRamp(): Promise<void>
}

// A sandboxed preload can require Electron, but no local runtime modules.
if (process.isMainFrame) {
  const palette: Palette = {
    sample: (swatch) => ipcRenderer.invoke('palette:sample', swatch),
    onSample(listener) {
      const receive = (_event: Electron.IpcRendererEvent, shade: Shade) => listener(shade)
      ipcRenderer.on('palette:sampled', receive)
      return () => {
        ipcRenderer.off('palette:sampled', receive)
      }
    },
    openRamp: () => ipcRenderer.invoke('palette:open'),
    readRamp: () => ipcRenderer.invoke('palette:read'),
    cancelRamp: () => ipcRenderer.invoke('palette:cancel'),
  }
  contextBridge.exposeInMainWorld('palette', palette)
}
