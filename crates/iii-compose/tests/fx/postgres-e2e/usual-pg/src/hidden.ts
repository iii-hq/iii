// Statements that show nothing in the rows, or less than they do. None of these functions is
// `confirmed`: see `engine/tests/fx_check_postgres.rs`.
import type { Delete, Fx, Write } from 'iii-sdk/fx'
import { db } from './pg.ts'
import type { Prices, Sales, Sessions } from './tables.ts'

/** No session is expired, and the function has no type. */
export async function purge() {
  await db.query('DELETE FROM sessions WHERE expires < now()')
  return { ok: true }
}

export async function purgeTyped() {
  await db.query('DELETE FROM sessions WHERE expires < now()') satisfies Fx<Delete<Sessions>>
  return { ok: true }
}

/** The rows of before are gone, and the type says only `Write`. */
export async function reload() {
  await db.query(`DROP INDEX prices_n; TRUNCATE prices; INSERT INTO prices VALUES ('new', 1);
    CREATE INDEX prices_n ON prices (n)`) satisfies Fx<Write<Prices>>
  return { ok: true }
}

/** It reads `customers` with a cursor, and a rollback ends it. */
export async function preview() {
  await db.query(`BEGIN; INSERT INTO sales VALUES (1, 1);
    DECLARE c CURSOR FOR SELECT * FROM customers; FETCH ALL FROM c; ROLLBACK`) satisfies Fx<Write<Sales>>
  return { ok: true }
}

/** Other functions can call this one: what it does now is not what they were checked with. */
export async function replaceFunction() {
  await db.query(`CREATE OR REPLACE FUNCTION prices_of() RETURNS bigint LANGUAGE sql
    AS 'SELECT count(*) FROM prices'`)
  return { ok: true }
}
