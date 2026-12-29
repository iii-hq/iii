// Who takes a connection on the loopback interface: the worker itself, or nobody.
import { execFileSync } from 'node:child_process'
import { createSocket } from 'node:dgram'
import { once } from 'node:events'
import { readdirSync, readFileSync, readlinkSync } from 'node:fs'
import { type AddressInfo, connect, createServer } from 'node:net'
import { networkInterfaces } from 'node:os'
import { setTimeout as sleep } from 'node:timers/promises'
import type { Connect, Fx, Host } from 'iii-sdk/fx'

type Cache = Host<'127.0.0.1', 6379>
type Address = { host?: string; port?: number }

/** What the server at an address says. */
async function hear({ host = '127.0.0.1', port = 6379 }: Address) {
  const socket = connect({ host, port })
  const [said] = await once(socket, 'data')
  socket.destroy()
  return String(said)
}

/** The same, or the error. */
async function ask(to: Address) {
  try {
    return await hear(to)
  } catch (error) {
    return (error as NodeJS.ErrnoException).code ?? String(error)
  }
}

/** A server of the function, for the time of `use`. */
async function withServer<T>(host: string, use: (port: number) => Promise<T>) {
  const server = createServer((socket) => socket.end('hi')).listen(0, host)
  await once(server, 'listening')
  try {
    return await use((server.address() as AddressInfo).port)
  } finally {
    server.close()
    await once(server, 'close')
  }
}

export async function own({ host = '127.0.0.1' }: Address) {
  const said = await withServer(host, (port) => hear({ host, port }))
  if (said !== 'hi') throw new Error(said)
  return { said }
}

export async function ownDatagram() {
  const to = createSocket('udp4').bind(0, '127.0.0.1')
  await once(to, 'listening')
  const from = createSocket('udp4')
  from.send('hi', to.address().port, '127.0.0.1')
  const [said] = await once(to, 'message')
  from.close()
  to.close()
  return { said: String(said) }
}

/** The packet socket of the check is there, and no descriptor of this process is it. */
export async function socketOfTheCheck() {
  const rows = readFileSync('/proc/net/packet', 'utf8').trim().split('\n').slice(1)
  const sockets = rows.map((row) => `socket:[${row.trim().split(/\s+/).at(-1)}]`)
  const mine = readdirSync('/proc/self/fd').map((fd) => link(fd))
  if (sockets.length !== 1 || mine.includes(sockets[0])) throw new Error(`${sockets} ${mine}`)
  return { sockets: sockets.length }
}

function link(fd: string) {
  try {
    return readlinkSync(`/proc/self/fd/${fd}`)
  } catch {
    return ''
  }
}

export async function typed() {
  const said = await ask({}) satisfies Fx<Connect<Cache>>
  return { said }
}

/** The second connection comes after the end of the server. */
export async function moment() {
  let free = 0
  const first = await withServer('127.0.0.1', (port) => ask({ port: (free = port) }))
  const second = await ask({ port: free })
  return { first, second }
}

/** `own`: the address of the VM. */
export async function nobody({ host, port }: Address) {
  const own = Object.values(networkInterfaces()).flat().find((address) => !address?.internal)
  return { said: await ask({ host: host === 'own' ? own?.address : host, port }) }
}

/** The socket is gone before the answer. */
export async function quick() {
  const socket = connect(6379, '127.0.0.1').on('error', () => {})
  await sleep(0)
  socket.destroy()
  return {}
}

export async function sendTo({ host = '127.0.0.1' }: Address) {
  const from = createSocket(host.includes(':') ? 'udp6' : 'udp4')
  from.send('hi', 53, host)
  await sleep(100)
  from.close()
  return {}
}

/** A process in a network namespace of its own: its loopback reaches nothing. */
export async function namespace() {
  const said = inNamespace('socket(my $of, PF_INET, SOCK_STREAM, 0) or die $!;', 7000)
  if (said !== 'Network is unreachable') throw new Error(said)
  return { said }
}

/** A socket from before the namespace stays on the network of the VM. */
export async function namespaceBefore() {
  return { said: inNamespace('my $of = $before;', 7007) }
}

function inNamespace(open: string, port: number) {
  const unshare = process.arch === 'arm64' ? 97 : 272
  const script = `
    socket(my $before, PF_INET, SOCK_STREAM, 0) or die $!;
    syscall(${unshare}, 0x40000000) == 0 or die $!;
    ${open}
    print connect($of, sockaddr_in(${port}, inet_aton('127.0.0.1'))) ? 'taken' : $!;
  `
  return execFileSync('perl', ['-MSocket', '-e', script], { encoding: 'utf8' })
}

/** The connection comes in the next case. */
export async function late() {
  setTimeout(() => ask({ port: 6380 }), 3000)
  return {}
}

export async function measure({ text = '', ms = 0 }: { text?: string; ms?: number }) {
  await sleep(ms)
  return { length: text.length }
}
