// A client of the protocol of Redis: one connection, one answer for each command. It connects
// again when the connection ends, as the libraries do.
import { once } from 'node:events'
import { connect as dial, type Socket } from 'node:net'

export type Client = { ask: (...words: string[]) => Promise<string>; next: () => Promise<string> }
type Waiting = { done: (answer: string) => void; failed: (error: Error) => void }

/** Where the reply at `at` ends, or 0 when a part of it is still on its way. */
function endOf(bytes: Buffer, at = 0): number {
  const line = bytes.indexOf('\r\n', at) + 2
  if (line < 2) return 0
  const kind = String.fromCharCode(bytes[at])
  const size = Number(bytes.toString('latin1', at + 1, line - 2))
  if (kind === '$' && size >= 0) return line + size + 2 <= bytes.length ? line + size + 2 : 0
  let end = line
  if (kind === '*') for (let part = 0; part < size && end; part++) end = endOf(bytes, end)
  return end
}

/** `hello`: the commands of each new connection. */
export async function connect(host: string, port: number, ...hello: string[][]): Promise<Client> {
  let socket: Socket | undefined
  const waiting: Waiting[] = []
  const early: string[] = []
  const answer = () => new Promise<string>((done, failed) => waiting.push({ done, failed }))
  const ask = async (...words: string[]) => {
    if (!socket) throw new Error('no connection')
    const parts = words.map((word) => `$${Buffer.byteLength(word)}\r\n${word}\r\n`)
    socket.write(`*${words.length}\r\n${parts.join('')}`)
    return await answer()
  }
  const open = async () => {
    const dialed = dial(port, host).setNoDelay(true)
    dialed.on('error', () => {})
    dialed.once('close', () => {
      socket = undefined
      for (const one of waiting.splice(0)) one.failed(new Error('the connection ended'))
      setTimeout(() => open().catch(() => {}), 100)
    })
    let rest: Buffer = Buffer.alloc(0)
    dialed.on('data', (bytes) => {
      rest = Buffer.concat([rest, bytes])
      for (let end = endOf(rest); end; end = endOf(rest)) {
        const reply = String(rest.subarray(0, end))
        rest = rest.subarray(end)
        const one = waiting.shift()
        one ? one.done(reply) : early.push(reply)
      }
    })
    await once(dialed, 'connect')
    socket = dialed
    for (const words of hello) {
      const said = await ask(...words)
      if (said.startsWith('-')) throw new Error(said)
    }
  }
  await open()
  return { ask, next: async () => early.shift() ?? (await answer()) }
}
