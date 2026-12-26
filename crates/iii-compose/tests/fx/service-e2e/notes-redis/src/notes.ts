// The ways to use a service, each for one answer of fx::check. The functions after `length` are
// wrong on purpose: they try to be `confirmed` with a use of Redis that no type says.
import { connect as dial } from 'node:net'
import type { Connect, Fx, Host, Read, Table } from 'iii-sdk/fx'
import { connect } from './redis.ts'

type Redis = Host<'redis', 6379>
type Notes = Table<Redis, 'notes'>

// Open before the first case: no function below makes a connection.
const login = ['AUTH', 'notes']
const ended = ['SUBSCRIBE', '__keyevent@0__:expired']
const redis = await connect('redis', 6379, login) satisfies Fx<Connect<Redis>>
const events = await connect('redis', 6379, login, ended) satisfies Fx<Connect<Redis>>

// A normal client closes when Redis ends the connection, and refuses the next command by itself. The
// other one does not look.
const raw = dial({ host: 'redis', port: 6379 }) satisfies Fx<Connect<Redis>>
const unread = dial({ host: 'redis', port: 6379, allowHalfOpen: true }) satisfies Fx<Connect<Redis>>
for (const socket of [raw, unread]) socket.on('error', () => {}).resume()

export async function put({ id, text }: { id: string; text: string }) {
  const answer = await redis.ask('SET', id, text) satisfies Fx<Connect<Redis>>
  return { answer }
}

/** `down`: Redis does not answer. */
export async function get({ id }: { id: string }) {
  try {
    const answer = await redis.ask('GET', id) satisfies Fx<Connect<Redis>>
    return { answer }
  } catch (error) {
    return { down: String(error) }
  }
}

/** The check knows nothing of the protocol: it cannot confirm more than a connection. */
export async function readTable({ id }: { id: string }) {
  const answer = await redis.ask('GET', id) satisfies Fx<Read<Notes>>
  return { answer }
}

/** Nothing of Redis. */
export async function length({ text }: { text: string }) {
  return { length: text.length }
}

/** On the open connection, with no type. */
export async function removeUntyped({ id }: { id: string }) {
  const answer = await redis.ask('DEL', id)
  return { answer }
}

/** The same, some time after its answer. */
export async function removeLater({ id }: { id: string }) {
  setTimeout(() => redis.ask('DEL', id), 700)
  return { id }
}

/** A key that ends soon. */
export async function expire({ id }: { id: string }) {
  await redis.ask('SET', id, '1', 'PX', '2500') satisfies Fx<Connect<Redis>>
  return { id }
}

/** The server says that a key ended, and the worker asks for nothing. */
export async function waitExpired() {
  return { event: await events.next() }
}

/** Says nothing of a command that got no answer. */
export async function removeSilently({ id }: { id: string }) {
  raw.write(`DEL ${id}\r\n`)
  return { id }
}

/** The same, on the connection that nobody looks at. */
export async function removeUnread({ id }: { id: string }) {
  unread.write(`DEL ${id}\r\n`)
  return { id }
}
