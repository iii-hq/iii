// postgres.js: the same functions as `pg.ts`, with other names: the check finds a function by its
// name.
import type { Connect, Delete, Fx, Read, Write } from 'iii-sdk/fx'
import postgres from 'postgres'
import type { Id, Orders, Pg, Prices, Stock } from './tables.ts'

const sql = postgres('postgres://shop_app:shop_app@pg:5432/shop', { max: 1 })

export async function jsOpen() {
  await sql`SELECT 1` satisfies Fx<Connect<Pg>>
}

export async function jsGet({ id }: Id) {
  const [order] = await sql`SELECT * FROM orders WHERE id = ${id}` satisfies Fx<Read<Orders>>
  return order
}

/** The driver prepares each statement with a parameter. */
export async function jsPrepared({ id }: Id) {
  let order
  for (let time = 0; time < 2; time++) {
    [order] = await sql`SELECT item FROM orders WHERE id = ${id}` satisfies Fx<Read<Orders>>
  }
  return order
}

export async function jsCursor() {
  let some = 0
  for await (const rows of sql`SELECT * FROM orders`.cursor(3) satisfies Fx<Read<Orders>>) {
    some += rows.length
    break
  }
  return { some }
}

export async function jsPut({ id }: Id) {
  await sql`INSERT INTO orders ${sql({ id, item: 'salt', qty: 1 })}` satisfies Fx<Write<Orders>>
  return { id }
}

export async function jsUpsert({ id }: Id) {
  await sql`INSERT INTO orders VALUES (${id}, 'tea', 1)
    ON CONFLICT (id) DO UPDATE SET qty = orders.qty + 1` satisfies Fx<Write<Orders>>
  return { id }
}

export async function jsBuy({ id }: Id) {
  await sql.begin(async (work) => {
    await work`UPDATE orders SET qty = qty + 1 WHERE id = ${id}` satisfies Fx<Write<Orders>>
    await work`UPDATE stock SET qty = qty - 1 WHERE item = 'tea'` satisfies Fx<Write<Stock>>
  })
  return { id }
}

export async function jsRemove({ id }: Id) {
  await sql`DELETE FROM orders WHERE id = ${id}` satisfies Fx<Delete<Orders>>
  return { id }
}

export async function jsReset() {
  await sql`TRUNCATE prices` satisfies Fx<Delete<Prices>>
  return { ok: true }
}
