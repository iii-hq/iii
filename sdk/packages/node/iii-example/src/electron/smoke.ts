import assert from 'node:assert/strict'
import { once } from 'node:events'
import { app, nativeTheme } from 'electron'
import { type IIIClient, InputStream } from 'iii-sdk'
import { createWindow } from './window'

// In-memory stand-in for engine routing. Exercise the actual handlers, SDK
// InputStream, BrowserWindow, isolated preload, renderer and IPC offline.
async function smoke() {
  const handlers = new Map<string, (input: unknown) => unknown>()
  let active = true
  let disposed = 0
  let shutdowns = 0
  let calls = 0
  let delivering = false
  let stopped = 0
  const worker = {
    registerFunction(id: string, handler: (input: unknown) => unknown) {
      handlers.set(id, handler)
      return { id, unregister: () => handlers.delete(id) }
    },
    currentInvocation: () => (delivering ? { activation: { observer_id: 'one' } } : undefined),
    getConnectionState: () => 'connected',
    observe(source: unknown, target: string) {
      assert.deepEqual(source, { function_id: 'palette::sample', capture: ['output'] })
      assert.equal(target, 'palette::sampled')
      return {
        id: 'one',
        get state() {
          return active ? 'active' : 'suspended'
        },
        async dispose() {
          disposed++
        },
      }
    },
    async call(request: { function_id: string; payload: unknown }) {
      calls++
      const id = request.function_id
      const result = handlers.get(id)?.(request.payload)
      if (id === 'palette::ramp') {
        const rows = (result as { body: AsyncIterable<Buffer> }).body
        async function* tracked() {
          try {
            yield* rows
          } finally {
            stopped++
          }
        }
        return { body: InputStream.from(tracked()) }
      }
      assert.equal(id, 'palette::sample')
      delivering = true
      try {
        handlers.get('palette::sampled')?.({
          function_id: id,
          status: 'success',
          observer_id: 'one',
          output: result,
          metadata: { extra: true },
        })
      } finally {
        delivering = false
      }
      return result
    },
    async shutdown() {
      shutdowns++
    },
  }
  const session = createWindow(worker as unknown as IIIClient, false)
  const contents = session.window.webContents
  const run = (script: string) => contents.executeJavaScript(script)
  try {
    await session.loaded
    assert.equal(await run('typeof require + typeof process'), 'undefinedundefined')
    assert.deepEqual(await run('Object.keys(window.palette).sort()'), [
      'cancelRamp',
      'onSample',
      'openRamp',
      'readRamp',
      'sample',
    ])
    const refused = await run("palette.sample({ function_id: 'other::call' }).catch(e => e.message)")
    assert.match(refused, /Palette request failed/)
    assert.doesNotMatch(refused, /Invalid swatch/)
    active = false
    await assert.rejects(run("palette.sample('foreground')"))
    active = true
    assert.equal(calls, 0)
    assert.throws(() => handlers.get('palette::sample')?.('other'))
    const expected = nativeTheme.shouldUseDarkColors ? 'black' : 'white'
    await run(`window.seen = []
      window.off = palette.onSample((...args) => window.seen.push(args))
      void 0`)
    handlers.get('palette::sampled')?.({
      function_id: 'palette::sample',
      status: 'success',
      observer_id: 'one',
      output: expected,
    })
    const sample = (value: 'background' | 'foreground') =>
      run(`(async () => {
      const observed = new Promise(resolve => {
        const off = palette.onSample(shade => { off(); resolve(shade) })
      })
      return Promise.all([palette.sample('${value}'), observed])
    })()`)
    assert.deepEqual(await sample('background'), [expected, expected])
    await run('window.off()')
    await sample('foreground')
    assert.deepEqual(await run('window.seen'), [[expected]])
    assert.equal(await run('document.querySelector("#observed").value'), expected === 'white' ? 'black' : 'white')
    await run('palette.openRamp()')
    assert.equal(await run('(async () => (await palette.readRamp()).byteLength)()'), 256)
    await run('palette.cancelRamp()')
    await assert.rejects(run('palette.readRamp()'))
    assert.equal(stopped, 1)
    await run('palette.openRamp()')
    await run('palette.readRamp()')
    const closed = once(session.window, 'closed')
    contents.reload()
    await closed
  } finally {
    await session.close()
    if (!session.window.isDestroyed()) session.window.destroy()
  }
  assert.equal(stopped, 2)
  assert.equal(handlers.size, 0)
  assert.equal(disposed, 1)
  assert.equal(shutdowns, 1)
}

app.on('window-all-closed', () => {
  // Keep the process alive to assert cleanup after reload.
})
setTimeout(() => app.exit(1), 15_000)
app
  .whenReady()
  .then(smoke)
  .then(
    () => {
      console.log('Electron palette smoke passed')
      app.exit(0)
    },
    (error) => {
      console.error(error)
      app.exit(1)
    },
  )
