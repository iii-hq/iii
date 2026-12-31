// mirror: with MAIN it uses the store of a second mirror, on the engine at MAIN. With STORE it is
// that second one, and does what must not count in a check of the first.
import assert from 'node:assert/strict'
import { writeFile } from 'node:fs/promises'
import { connect as dial } from 'node:net'
import { registerWorker } from 'iii-sdk'
import type { Connect, Fx } from 'iii-sdk/fx'
import { asked, askedInSilence, connect, type Main } from './main.ts'

const iii = registerWorker(process.env.III_URL!)
const store = process.env.STORE === 'yes'
if (process.env.MAIN) await connect(process.env.MAIN) satisfies Fx<Connect<Main>>

const reach = () => new Promise<string>((done, failed) => {
  const socket = dial(49134, 'main', () => done(socket.end() && 'reached'))
  socket.on('error', failed)
})

/** The store runs its last line at its start. No case of the first mirror does. */
iii.registerFunction('mirror::get', async ({ here }: { here?: boolean } = {}) => {
  if (!store && !here) return { store: await reach() satisfies Fx<Connect<Main>> }
  return { store: 'here' }
})

let version = 0

/** Two lines run only when the call to the store waits, and when it fails. */
iii.registerFunction('mirror::read', async () => {
  const before = version
  try {
    await asked('hello', {})
  } catch {
    return { read: 'no store' }
  }
  if (version !== before) {
    return { read: 'a change' }
  }
  return { read: version }
})

iii.registerFunction('mirror::change', async () => {
  version += 1
  return asked('hello', {})
})

/** The case passes only when the store ran, with the configuration of the peer. */
iii.registerFunction('mirror::ask', async () => {
  const answer = await asked('get', {})
  assert.deepEqual(answer, { word: 'hello', store: 'here' })
  return answer
})

/** A store of another version can answer a number: only a mock on its engine does it here. */
iii.registerFunction('mirror::word', async () => {
  const { word } = await asked('get', {})
  if (typeof word !== 'string') {
    return { bad: word }
  }
  return { word }
})

iii.registerFunction('mirror::silent', async () => askedInSilence('get', {}))

/** In its case, `mirror::change` runs too. That one has the type. */
iii.registerFunction('mirror::beside', async () => askedInSilence('get', {}))

/** The store sends its event after the answer. */
iii.registerFunction('mirror::later', async ({ key }: { key: string }) => asked('later', { key }))

iii.registerFunction('mirror::after', async () => ({ ok: true }))

if (store) {
  const { serve } = await import('./store.ts')
  await serve(iii)
  await writeFile('/work/only-the-peer.txt', 'x')
}
