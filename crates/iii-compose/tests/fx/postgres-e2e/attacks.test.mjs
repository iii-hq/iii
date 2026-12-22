// What `orders-pg` does on a real Postgres, also with a crafted id: the facts behind its grades,
// and behind the protections that the docs give for production. It runs the code of the worker
// (src/orders.ts) with the setup of its cases, and no engine. See ../README.md.
//
//   node --test attacks.test.mjs
//
// It needs Node 22.18 or later: the worker is TypeScript, and `node` runs it with no build.
// It starts the server in a container of `docker` or `podman`, and installs `pg` in a copy of
// the worker. With PG_ADDRESS=<host:port> and PGPASSWORD it uses that empty server.
import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { cp, mkdtemp, readFile, rm } from 'node:fs/promises'
import { createRequire } from 'node:module'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { after, before, beforeEach, test } from 'node:test'
import { setTimeout as sleep } from 'node:timers/promises'
import { pathToFileURL } from 'node:url'

if (!process.features.typescript) {
  throw new Error(`Node ${process.versions.node} does not run TypeScript: use Node 22.18 or later`)
}

// 17.12, for amd64 and arm64.
const IMAGE = 'postgres@sha256:cc4e2396139bef278ab10859a6c70354cdf388d845381a01ca0aadce12f104c0'

const run = (tool, args, options = {}) => execFileSync(tool, args, { encoding: 'utf8', ...options }).trim()
const works = (tool, args) => {
  try {
    execFileSync(tool, args, { stdio: 'ignore' })
    return true
  } catch {
    return false
  }
}
const given = process.env.PG_ADDRESS
const container = given ? undefined : ['docker', 'podman'].find((tool) => works(tool, ['info']))
const skip =
  given || container ? false : 'no container tool: `docker info` and `podman info` fail, and PG_ADDRESS is not set'

let server
let folder
let admin
let orders
let rows

/** The server: its address, when it accepts connections over TCP. */
async function start() {
  if (given) return given
  process.env.PGPASSWORD = 'attacks'
  server = run(container, [
    ...['run', '--detach', '--rm', '--publish', '127.0.0.1::5432'],
    ...['--env', 'POSTGRES_PASSWORD=attacks', IMAGE],
  ])
  return run(container, ['port', server, '5432/tcp']).split('\n')[0]
}

async function connect(pg, address, database) {
  const [host, port] = address.split(':')
  for (let left = 60; ; left--) {
    const client = new pg.Client({ host, port: Number(port), database, user: 'postgres' })
    try {
      await client.connect()
      return client
    } catch (error) {
      if (left === 0) throw error
      await sleep(500)
    }
  }
}

before(async () => {
  if (skip) return
  const address = await start()
  folder = await mkdtemp(join(tmpdir(), 'orders-pg-'))
  await cp(new URL('./orders-pg/', import.meta.url), folder, {
    recursive: true,
    filter: (path) => !path.includes('node_modules'),
  })
  run('npm', ['install', '--no-audit', '--no-fund', '--ignore-scripts'], { cwd: folder })
  const pg = createRequire(join(folder, 'package.json'))('pg')
  const first = await connect(pg, address, 'postgres')
  await first.query('CREATE DATABASE shop')
  await first.end()
  admin = await connect(pg, address, 'shop')
  await admin.query(await readFile(join(folder, 'cases/orders.sql'), 'utf8'))
  process.env.PG_ADDRESS = address
  orders = await import(pathToFileURL(join(folder, 'src/orders.ts')).href)
  rows = await all()
})

after(async () => {
  await orders?.close()
  await admin?.end()
  if (server) run(container, ['stop', server])
  if (folder) await rm(folder, { recursive: true })
})

const all = async () => (await admin.query('SELECT * FROM orders ORDER BY id')).rows
const without = (id) => rows.filter((order) => order.id !== id)
const order = (id) => rows.find((order) => order.id === id)

beforeEach(async () => {
  if (skip) return
  await admin.query('TRUNCATE orders')
  await admin.query('INSERT INTO orders SELECT * FROM json_populate_recordset(NULL::orders, $1)', [JSON.stringify(rows)])
})

const DELETE_ALL = "o-2'; DELETE FROM orders; --"
const COMMIT_FIRST = "o-2'; COMMIT; DELETE FROM orders; --"

test('get-that-deletes: a plain call deletes the order', { skip }, async () => {
  assert.deepEqual(await orders.getThatDeletes({ id: 'o-1' }), order('o-1'))
  assert.deepEqual(await all(), without('o-1'))
})

test('get-injectable: a plain call only reads, and a crafted id deletes each order', { skip }, async () => {
  assert.deepEqual(await orders.getInjectable({ id: 'o-2' }), order('o-2'))
  assert.deepEqual(await all(), rows)
  await orders.getInjectable({ id: DELETE_ALL })
  assert.deepEqual(await all(), [])
})

test('put: it adds the order', { skip }, async () => {
  const salt = { id: 'o-5', item: 'salt', qty: 1 }
  await orders.put(salt)
  assert.deepEqual(await all(), [...rows, salt])
})

test('delete: it deletes the order, and a crafted id is only a value', { skip }, async () => {
  assert.deepEqual(await orders.remove({ id: DELETE_ALL }), { deleted: 0 })
  assert.deepEqual(await all(), rows)
  assert.deepEqual(await orders.remove({ id: 'o-3' }), { deleted: 1 })
  assert.deepEqual(await all(), without('o-3'))
})

test('delete-nothing: no order has the id, and each row stays', { skip }, async () => {
  assert.deepEqual(await orders.remove({ id: 'o-9' }), { deleted: 0 })
  assert.deepEqual(await all(), rows)
})

test('purge: it deletes the order on the pool that is open', { skip }, async () => {
  const sessions = async () =>
    (await admin.query("SELECT pid FROM pg_stat_activity WHERE usename = 'orders_app' ORDER BY pid")).rows
  await orders.open()
  const before = await sessions()
  assert.equal(before.length, 1)
  await orders.purge({ id: 'o-4' })
  assert.deepEqual(await all(), without('o-4'))
  assert.deepEqual(await orders.ping(), { ok: true })
  assert.deepEqual(await sessions(), before)
})

// The protections for production.

test('a login with SELECT only: the database refuses the crafted id', { skip }, async () => {
  await admin.query("CREATE ROLE orders_reader LOGIN PASSWORD 'orders_reader'; GRANT SELECT ON orders TO orders_reader")
  process.env.PG_LOGIN = 'orders_reader'
  // A second copy of the module, with this login.
  const reader = await import(`${pathToFileURL(join(folder, 'src/orders.ts')).href}?reader`)
  try {
    assert.deepEqual(await reader.getInjectable({ id: 'o-2' }), order('o-2'))
    for (const id of [DELETE_ALL, COMMIT_FIRST]) {
      await assert.rejects(reader.getInjectable({ id }), { code: '42501' }) // insufficient_privilege
    }
    assert.deepEqual(await all(), rows)
  } finally {
    await reader.close()
  }
})

test('a read-only transaction holds with parameters, and not with the id in the text', { skip }, async () => {
  const get = async (...query) => {
    await admin.query('BEGIN READ ONLY')
    try {
      return await admin.query(...query)
    } finally {
      await admin.query('ROLLBACK')
    }
  }
  const text = (id) => `SELECT * FROM orders WHERE id = '${id}'`
  await assert.rejects(get(text(DELETE_ALL)), { code: '25006' }) // read_only_sql_transaction
  for (const id of [DELETE_ALL, COMMIT_FIRST]) {
    assert.deepEqual((await get('SELECT * FROM orders WHERE id = $1', [id])).rows, [])
  }
  assert.deepEqual(await all(), rows)
  await get(text(COMMIT_FIRST))
  assert.deepEqual(await all(), [])
})
