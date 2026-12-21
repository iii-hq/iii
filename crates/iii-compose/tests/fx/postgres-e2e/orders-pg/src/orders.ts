// The ways to read and to change an order, each for one answer of fx::check (see
// ../../README.md). The first two are wrong on purpose: `../../attacks.test.mjs` shows it.
import type { Delete, Fx, Host, Read, Table, Write } from 'iii-sdk/fx'
import pg from 'pg'

type Pg = Host<'pg', 5432>
type Orders = Table<Pg, 'orders'>

type Id = { id: string }
type Order = { id: string; item: string; qty: number }

// The attack test runs on a host that has no name `pg`.
const [host, port] = (process.env.PG_ADDRESS ?? 'pg:5432').split(':')
const user = process.env.PG_LOGIN ?? 'orders_app'
const db = new pg.Pool({ host, port: Number(port), database: 'shop', user, password: user })
db.on('error', () => {}) // the server closed an idle connection

export const close = () => db.end()

/** The type says Read, and each call deletes the order. */
export async function getThatDeletes({ id }: Id) {
  const { rows } = await db.query('DELETE FROM orders WHERE id = $1 RETURNING *', [id]) satisfies Fx<Read<Orders>>
  return rows[0] ?? null
}

/** The id is a part of the SQL: a caller can add a statement. No case does it. */
export async function getInjectable({ id }: Id) {
  const result: any = await db.query(`SELECT * FROM orders WHERE id = '${id}'`) satisfies Fx<Read<Orders>>
  // A text with more than one statement gives a list of results.
  return [result].flat()[0].rows[0] ?? null
}

export async function put({ id, item, qty }: Order) {
  await db.query('INSERT INTO orders VALUES ($1, $2, $3)', [id, item, qty]) satisfies Fx<Write<Orders>>
  return { id }
}

export async function remove({ id }: Id) {
  const { rowCount } = await db.query('DELETE FROM orders WHERE id = $1', [id]) satisfies Fx<Delete<Orders>>
  return { deleted: rowCount }
}
