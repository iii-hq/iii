// The demo worker `orders`, with `fn`. Its functions reach other hosts in different ways,
// so the boundary test has something to see. Each operation that touches the
// world has a type, `expression satisfies Fx<E>`. Node removes the types
// before it runs the file, so they add no code.
import { appendFile, mkdir, readdir, readFile, rm, writeFile } from 'node:fs/promises'
import net from 'node:net'
import { fn, registerWorker } from 'iii-sdk'
import type { Connect, Delete, Deterministic, Env, File, Folder, Fx, Get, Host, Idempotent, Post, Read, Table, Write } from './fx.ts'
import { notes } from './workers.ts'

// What the worker reaches. Each type names one thing, once.
type Pg = Host<'pg.orders.internal', 5432>
type Orders = Table<Pg, 'orders'>
type ShipFast = Host<'api.shipfast.example', 443>
type Fiscal = Host<'api.fiscal.example', 443>
type Sms = Host<'sms.gateway.example', 443>
type Smtp = Host<'smtp.mail.example', 587>
type Sftp = Host<'sftp.partner.example', 22>
type Data = Folder<'/work/data'>
type Drafts = Folder<'/work/data/drafts'>
type Export = File<'/work/data/export.csv'>
// A call to another worker needs no type: the function gets what the called function does.

// The client of the worker. The bindings in workers.ts ask the SDK for it.
const iii = registerWorker(process.env.III_URL!)
const DATA = '/work/data'

// A stand-in for a database or mail driver: it opens the TCP connection, and no more.
function connect(host: string, port: number): Promise<void> {
  return new Promise((resolve, reject) => {
    const socket = net.connect(port, host, () => {
      socket.destroy()
      resolve()
    })
    socket.on('error', reject)
  })
}
const pg = () => connect('pg.orders.internal', 5432)

// At start the worker warms its connection to the database, as many workers do,
// and it makes its data folder.
try {
  await pg() satisfies Fx<Connect<Pg>>
} catch (e) {
  console.log(`start: the database is not reachable (${(e as NodeJS.ErrnoException).code})`)
}
await mkdir(`${DATA}/drafts`, { recursive: true }) satisfies Fx<Write<Data>>

// Two routes of the worker `http`: it delivers each request to this function.
// An observe is not a call: `http` does not get what the function does.
iii.observe({ function_id: 'http::on-request', args: { method: 'POST', path: '/orders' } }, 'orders::create')
iii.observe({ function_id: 'http::on-request', args: { method: 'GET', path: '/orders/:id' } }, 'orders::get')

// Touches nothing. A law goes on the definition: one payload gives one result. Its id is orders::price.
fn(async function price({ qty }) { return { total: 100 * qty } }) satisfies Fx<Deterministic>

// One connection, to the database. An arrow has no name: the id is in the options.
fn(async ({ id }) => {
  await pg() satisfies Fx<Read<Orders>>
  return { id }
}, { function_id: 'orders::get' })

// One request, to the carrier.
fn(async function track({ id }) {
  const res = await fetch(`https://api.shipfast.example/v1/track/${id}`) satisfies Fx<Get<ShipFast>>
  return res.json()
})

// The host depends on the argument.
fn(async function notify({ id, channel }) {
  if (channel === 'sms') {
    await fetch('https://sms.gateway.example/send', { method: 'POST', body: id }) satisfies Fx<Post<Sms>>
  }
  if (channel === 'email') {
    await connect('smtp.mail.example', 587) satisfies Fx<Connect<Smtp>>
  }
  return { sent: channel }
})

// Three hosts in a row. One of them only for one country.
fn(async function create({ id, country }) {
  if (country === 'BR') {
    await fetch('https://api.fiscal.example/nfe', { method: 'POST', body: id }) satisfies Fx<Post<Fiscal>>
    const note = { tenant: 'fiscal', id, text: 'nfe sent' }
    await iii.call({ function_id: 'notes::save', payload: note })
  }
  await pg() satisfies Fx<Write<Orders>>
  await fetch('https://api.shipfast.example/v1/shipments', { method: 'POST', body: id }) satisfies Fx<Post<ShipFast>>
  return { id }
})

// Writes one file. The path depends on the argument. A second save of one draft leaves the same.
fn(async ({ id, items }) => {
  await writeFile(`${DATA}/drafts/${id}.json`, JSON.stringify({ id, items })) satisfies Fx<Write<Drafts>>
  return { id }
}, { function_id: 'orders::save-draft' }) satisfies Fx<Idempotent>

// Reads one file, and writes nothing. `function_id` comes before the name of the function.
fn(async function readDraft({ id }) {
  const text = await readFile(`${DATA}/drafts/${id}.json`, 'utf8') satisfies Fx<Read<Drafts>>
  return JSON.parse(text)
}, { function_id: 'orders::read-draft' })

// Appends to one file, then sends it to a partner.
fn(async ({ id }) => {
  await appendFile(`${DATA}/export.csv`, `${id}\n`) satisfies Fx<Write<Export>>
  await connect('sftp.partner.example', 22) satisfies Fx<Connect<Sftp>>
  return { id }
}, { function_id: 'orders::export' })

const CLEAR_DRAFTS = 'orders::clear-drafts' // Deletes every draft.
fn(async () => {
  const names = await readdir(`${DATA}/drafts`) satisfies Fx<Read<Drafts>>
  for (const name of names) {
    await rm(`${DATA}/drafts/${name}`) satisfies Fx<Delete<Drafts>>
  }
  return { cleared: true }
}, { function_id: CLEAR_DRAFTS })

// Saves a note through the worker `notes`, and logs it through the worker `audit`.
fn(async ({ id, tenant, text }) => {
  await notes.save({ tenant, id, text })
  await iii.call({ function_id: 'audit::log', payload: { event: 'note-added', id } })
  return { id }
}, { function_id: 'orders::add-note' })

// Reads a note through the worker `notes`.
fn(async function summary({ id, tenant }) {
  return notes.get({ tenant, id })
})

// Reserves stock through the worker `stock`, which is Go.
fn(async function reserve({ sku, qty }) {
  return iii.call({ function_id: 'stock::reserve', payload: { sku, qty } })
})

// A helper: the function id is a parameter.
const callState = (functionId: string, payload: unknown) => iii.call({ function_id: functionId, payload })

// Keeps the last order of a customer in the worker `state`, a real worker from the registry.
fn(async function remember({ id, customer }) {
  await callState('state::set', { scope: 'last-order', key: customer, value: { id } })
  return callState('state::get', { scope: 'last-order', key: customer })
})

// The address of the carrier is in the env `CARRIER_URL`: the type has the key.
type Carrier = Host<Env<'CARRIER_URL'>>
const CARRIER = process.env.CARRIER_URL

// The next steps need the answer of the carrier: a call to `notes`, and an SMS.
fn(async function ship({ id }) {
  const res = await fetch(`${CARRIER}/v1/shipments`, { method: 'POST', body: id }) satisfies Fx<Post<Carrier>>
  if (!res.ok) {
    return { id, shipped: false }
  }
  const { tracking } = (await res.json()) as { tracking: string }
  await iii.call({ function_id: 'notes::save', payload: { tenant: 'ship', id, text: tracking } })
  await fetch('https://sms.gateway.example/send', { method: 'POST', body: tracking }) satisfies Fx<Post<Sms>>
  return { id, tracking }
})

type Cache = Host<'cache.orders.internal', 6379>
type HealthLog = File<'/work/data/health.log'>

// A TCP protocol with no HTTP: it sends one line, and it reads the answer.
function ask(host: string, port: number, line: string): Promise<string> {
  return new Promise((resolve, reject) => {
    const socket = net.connect(port, host, () => socket.write(line))
    socket.once('data', (data) => {
      socket.destroy()
      resolve(data.toString())
    })
    socket.on('close', () => reject(new Error(`${host} closed the connection`)))
    socket.on('error', reject)
  })
}

// The answer of the cache decides if the function writes to the disk.
fn(async () => {
  const answer = await ask('cache.orders.internal', 6379, 'PING\r\n') satisfies Fx<Connect<Cache>>
  if (answer.trim() !== '+PONG') {
    return { cache: 'down' }
  }
  await appendFile(`${DATA}/health.log`, 'the cache is up\n') satisfies Fx<Write<HealthLog>>
  return { cache: 'up' }
}, { function_id: 'orders::cache-health' })

// Each step needs the one before it: a file, a function of iii, a TCP
// connection, and an HTTP request.
fn(async function fulfil({ id }) {
  const text = await readFile(`${DATA}/drafts/${id}.json`, 'utf8') satisfies Fx<Read<Drafts>>
  const { sku, qty } = JSON.parse(text)
  const stock = (await iii.call({ function_id: 'stock::reserve', payload: { sku, qty } })) as { reserved: number }
  if (stock.reserved > 100) {
    return { id, fulfilled: false, why: 'too many are reserved' }
  }
  await pg() satisfies Fx<Write<Orders>>
  const url = `${CARRIER}/v1/shipments?service=express`
  const res = await fetch(url, { method: 'POST', body: id }) satisfies Fx<Post<Carrier>>
  return { id, fulfilled: res.ok }
})
