// node-postgres.
import type { Connect, Delete, Fx, Read, Write } from 'iii-sdk/fx'
import pg from 'pg'
import Cursor from 'pg-cursor'
import type { Id, Orders, Pg, Prices, Stock } from './tables.ts'

export const db = new pg.Pool({
  ...{ host: 'pg', port: 5432, database: 'shop', user: 'shop_app', password: 'shop_app' },
  idleTimeoutMillis: 0,
  max: 1,
})
db.on('error', () => {}) // the server closed an idle connection

export async function pgOpen() {
  const client = await db.connect() satisfies Fx<Connect<Pg>>
  client.release()
}

export async function pgGet({ id }: Id) {
  const { rows } = await db.query('SELECT * FROM orders WHERE id = $1', [id]) satisfies Fx<Read<Orders>>
  return rows[0]
}

/** A statement with a name: the driver prepares it one time. */
export async function pgPrepared({ id }: Id) {
  const query = { name: 'order', text: 'SELECT item FROM orders WHERE id = $1', values: [id] }
  await db.query(query) satisfies Fx<Read<Orders>>
  const { rows } = await db.query(query) satisfies Fx<Read<Orders>>
  return rows[0]
}

export async function pgCursor() {
  const client = await db.connect()
  try {
    const rows = client.query(new Cursor('SELECT * FROM orders'))
    const some = await rows.read(3) satisfies Fx<Read<Orders>>
    await rows.close()
    return { some: some.length }
  } finally {
    client.release()
  }
}

export async function pgPut({ id }: Id) {
  await db.query('INSERT INTO orders VALUES ($1, $2, 1)', [id, 'salt']) satisfies Fx<Write<Orders>>
  return { id }
}

export async function pgUpsert({ id }: Id) {
  await db.query(
    'INSERT INTO orders VALUES ($1, $2, 1) ON CONFLICT (id) DO UPDATE SET qty = orders.qty + 1',
    [id, 'tea'],
  ) satisfies Fx<Write<Orders>>
  return { id }
}

/** Two tables in a transaction. After an error the pool closes the connection: the server rolls back. */
export async function pgBuy({ id }: Id) {
  const client = await db.connect()
  let done = false
  try {
    await client.query('BEGIN')
    await client.query('UPDATE orders SET qty = qty + 1 WHERE id = $1', [id]) satisfies Fx<Write<Orders>>
    await client.query('UPDATE stock SET qty = qty - 1 WHERE item = $1', ['tea']) satisfies Fx<Write<Stock>>
    await client.query('COMMIT')
    done = true
  } finally {
    client.release(!done)
  }
  return { id }
}

export async function pgRemove({ id }: Id) {
  await db.query('DELETE FROM orders WHERE id = $1', [id]) satisfies Fx<Delete<Orders>>
  return { id }
}

/** A table with a primary key and an index. */
export async function pgReset() {
  await db.query('TRUNCATE prices') satisfies Fx<Delete<Prices>>
  return { ok: true }
}
