import assert from 'node:assert/strict'
import test from 'node:test'
import { InputStream } from 'iii-sdk'
import { createRamp } from './ramp'

test('pulls one chunk per read and copies only its bytes', async () => {
  let pulls = 0
  async function* chunks() {
    pulls++
    yield Buffer.from([7, 8, 9]).subarray(1, 2)
    pulls++
    yield Buffer.from([10])
  }
  const ramp = createRamp(async () => InputStream.from(chunks()))
  await ramp.open()
  await assert.rejects(ramp.open())
  assert.equal(pulls, 0)
  const first = await ramp.read()
  assert.deepEqual(first, new Uint8Array([8]))
  assert.equal(first.buffer.byteLength, 1)
  assert.equal(pulls, 1)
  assert.deepEqual(await ramp.read(), new Uint8Array([10]))
  assert.equal(await ramp.read(), null)
  await assert.rejects(ramp.read())
})

test('cancel interrupts a stalled read and closes the producer', async () => {
  let stopped = false
  const source = new ReadableStream<Uint8Array>({
    cancel: () => {
      stopped = true
    },
  })
  const ramp = createRamp(async () => InputStream.from(source))
  await ramp.open()
  const pending = assert.rejects(ramp.read())
  await assert.rejects(ramp.read())
  await ramp.cancel()
  await pending
  assert.equal(stopped, true)
})

test('late open after cancellation cannot resurrect the stream', async () => {
  let resolve!: (input: InputStream) => void
  const ramp = createRamp(
    () =>
      new Promise((done) => {
        resolve = done
      }),
  )
  const opening = assert.rejects(ramp.open())
  await ramp.cancel()
  const late = InputStream.from('late')
  resolve(late)
  await opening
  await assert.rejects(late.bytes())
  await assert.rejects(ramp.read())
})

test('rejects oversized frames, excess total bytes and failed producers', async () => {
  const full = Buffer.alloc(16 * 1024)
  const failed = new ReadableStream<Uint8Array>({
    start(controller) {
      controller.error(new Error('producer failed'))
    },
  })
  for (const source of [[Buffer.alloc(full.length + 1)], [full, full, full, full, full], failed]) {
    const ramp = createRamp(async () => InputStream.from(source))
    await ramp.open()
    if (Array.isArray(source) && source.length === 5) {
      for (let i = 0; i < 4; i++) await ramp.read()
    }
    await assert.rejects(ramp.read())
    await assert.rejects(ramp.read())
  }
})

test('abandoning a ramp cancels even an unread stream at its deadline', async (t) => {
  t.mock.timers.enable({ apis: ['setTimeout'] })
  let stopped = false
  const source = new ReadableStream<Uint8Array>({
    cancel: () => {
      stopped = true
    },
  })
  const ramp = createRamp(async () => InputStream.from(source))
  await ramp.open()
  t.mock.timers.tick(30_000)
  await assert.rejects(ramp.read())
  assert.equal(stopped, true)
})
