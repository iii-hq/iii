// A proof at work, live: one engine, the real `state` worker of iii-hq/workers, and clients of the
// Node SDK. Every step asserts what it shows; the process fails on the first difference.
//
//   iii call fx::prove path=<workers>/state         # writes the proof, and builds the binary
//   node demo.mjs --iii <iii> --sdk <built Node SDK> --state <binary> --broken <binary>
//        --interface <workers>/state/interface.json --programs <folder of the records, ~/.iii/compose/fx-programs> --checkers <folder>
//
// `--broken` is a build of `state` whose Rust changed and whose proof did not.
//
// The script takes the place of Compose and of the sandbox: it holds the control secret, says that
// the run is sealed, and vouches for the binary from the record that fx::prove made. So this shows
// what the engine does with the evidence, and not a sandbox.
import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { createHash, randomBytes } from 'node:crypto'
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { createServer } from 'node:net'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'
import { parseArgs } from 'node:util'

const text = { type: 'string' }
const { values: args } = parseArgs({
  options: { iii: text, sdk: text, state: text, broken: text, programs: text, interface: text, checkers: text, json: text, calls: text },
})
for (const name of ['iii', 'state', 'broken', 'programs', 'interface', 'checkers']) args[name] = resolve(args[name])
const { registerWorker } = await import(resolve(args.sdk, 'dist/index.mjs'))
const folder = mkdtempSync(join(tmpdir(), 'proven-state-'))
const sha256 = (data) => createHash('sha256').update(data).digest('hex')
const sleep = (ms) => new Promise((done) => setTimeout(done, ms))
const ms = (since) => +(performance.now() - since).toFixed(1)
const report = { steps: [] }
const step = (name, detail) => {
  report.steps.push({ name, ...detail })
  console.log(`\n${report.steps.length}. ${name}`)
  for (const [key, value] of Object.entries(detail ?? {})) console.log(`   ${key}: ${JSON.stringify(value)}`)
}
const freePort = () =>
  new Promise((done) => {
    const server = createServer().listen(0, '127.0.0.1', () => {
      const { port } = server.address()
      server.close(() => done(port))
    })
  })
async function until(what, check, every = 5, budget = 20000) {
  const end = Date.now() + budget
  for (let last; ; await sleep(every)) {
    try {
      const value = await check()
      if (value) return value
    } catch (error) {
      last = error
    }
    if (Date.now() > end) throw new Error(`${what} did not happen in ${budget} ms: ${last ?? ''}`)
  }
}

// ── The engine, started as Compose starts it ────────────────────────────────
const [port, sealedPort] = [await freePort(), await freePort()]
const [url, sealedUrl] = [`ws://127.0.0.1:${port}`, `ws://127.0.0.1:${sealedPort}`]
const control = randomBytes(32).toString('hex')
writeFileSync(
  join(folder, 'engine.yaml'),
  `workers:\n  - name: iii-worker-manager\n    config: { host: 127.0.0.1, port: ${port} }\n  - name: configuration\n    config: { adapter: { name: fs, config: { directory: ${join(folder, 'configuration')} } } }\n`,
)
const children = []
const start = (program, argv, env, cwd = folder, stdin = 'ignore') => {
  mkdirSync(cwd, { recursive: true })
  const child = spawn(program, argv, {
    cwd,
    env: { PATH: process.env.PATH, HOME: folder, III_TELEMETRY_ENABLED: 'false', ...env },
    stdio: [stdin, 'pipe', 'pipe'],
  })
  child.log = ''
  for (const stream of [child.stdout, child.stderr]) stream.on('data', (text) => (child.log = (child.log + text).slice(-20000)))
  children.push(child)
  return child
}
process.on('exit', () => children.forEach((child) => child.kill('SIGKILL')))
const startEngine = () => {
  const engine = start(
    args.iii,
    ['--config', join(folder, 'engine.yaml')],
    { III_COMPOSE_ENGINE_LIFELINE_STDIN: '2', III_FX_CHECKERS: args.checkers, III_FX_PROOFS: join(folder, 'proofs') },
    folder,
    'pipe',
  )
  engine.stdin.write(`${JSON.stringify({ fx: { control, sealed_listener: `127.0.0.1:${sealedPort}`, breaches: join(folder, 'breaches.json') } })}\n`)
  return engine
}
let engine = startEngine()

/** Kills the engine, as a crash does. The next one takes the same ports, so it waits for this one to be gone. */
const crash = async () => {
  engine.kill('SIGKILL')
  if (engine.exitCode === null && engine.signalCode === null) await new Promise((done) => engine.once('exit', done))
}

const client = (workerName, fx) => registerWorker(url, { workerName, fx, invocationTimeoutMs: 8000, enableMetricsReporting: false, otel: { enabled: false } })
const operator = client('operator')
const call = (iii, function_id, payload = {}) => iii.call({ function_id, payload })
const up = () => until('the engine', () => call(operator, 'engine::workers::list'), 25)
await up().catch((error) => {
  console.error(engine.log)
  throw error
})

const CAS = 'state::compare-and-set'
const info = (id = CAS) => call(operator, 'engine::functions::info', { function_id: id })
/** Compose: what a sealed run of `binary` executes, by the record that fx::prove made of it. */
const recorded = (binary) => {
  const digest = sha256(readFileSync(binary))
  const record = join(args.programs, `${digest}.json`)
  return existsSync(record) ? JSON.parse(readFileSync(record, 'utf8')).programs : {}
}
const worker = (binary, connection) =>
  start(binary, [], { III_WORKER_NAME: 'state', III_NAMESPACE: 'default', RUST_LOG: 'warn', III_INTERFACE: args.interface, ...connection }, join(folder, 'state'))
const stop = async (child) => {
  child.kill('SIGTERM')
  await new Promise((done) => (child.exitCode === null ? child.once('exit', done) : done()))
  await until('the worker leaves', async () => !(await info().catch(() => undefined)))
}
let lease
/** One sealed run of `binary`. Gives the times from its start. */
async function sealed(binary) {
  const run = { control_token: control, namespace: 'default', worker: 'state' }
  const [seal_id, token] = [randomBytes(16).toString('hex'), randomBytes(32).toString('hex')]
  const identity = `sha256:${sha256(readFileSync(binary))}`
  await call(operator, 'engine::fx::seal::arm', {
    ...run, seal_id, generation: `sha256:${sha256('seal')}`, package: identity, token_hash: sha256(token), fx: { ceiling: 'confirmed' }, config_name: 'state',
  })
  const since = performance.now()
  const child = worker(binary, { III_URL: sealedUrl, III_TOKEN: token })
  const first = await until('state registers', info).catch((error) => {
    console.error(child.log)
    throw error
  })
  const live = ms(since)
  const receipt = { run: { vm_id: 'stand-in', instance: 1, seal_id }, boundary: 'jail' }
  await call(operator, 'engine::fx::seal::ready', { ...run, package: identity, receipt })
  // The lease of a run is renewed by its pages, as Compose relays them.
  const page = { run: receipt.run, events: [], next: 0, dropped: 0 }
  clearInterval(lease)
  lease = setInterval(() => call(operator, 'engine::fx::seal::events', { ...run, after: 0, page }).catch(() => {}), 1000)
  const programs = recorded(binary)
  if (Object.keys(programs).length) await call(operator, 'engine::fx::proof::vouch', { ...run, seal_id, package: identity, programs })
  return { child, first, live, since, seal: { ...run, seal_id } }
}
const end = async ({ child, seal }) => {
  clearInterval(lease)
  await call(operator, 'engine::fx::seal::revoke', { ...seal, reason: 'stop' })
  await stop(child)
}

// ── The user's choice: two callers, and only the grade of their grant differs ─
const everything = { read: 'all', write: 'all', delete: 'all', connects: 'all' }
const caller = (grade) => client(`${grade}-agent`, { tiers: [{ name: grade, grade, effects: everything }] })
const agents = { proven: caller('proven'), declared: caller('declared') }
const outcome = async (iii, payload) => {
  try {
    return { ok: await call(iii, CAS, payload) }
  } catch (error) {
    return { refused: error.code ?? error.message }
  }
}
const who = async (key) => ({
  'a caller that wants proven': 'ok' in (await outcome(agents.proven, { scope: 'who', key: `${key}-1`, value: 1 })),
  'a caller that wants declared': 'ok' in (await outcome(agents.declared, { scope: 'who', key: `${key}-2`, value: 1 })),
})

/** Callers from many sites claim the same items at once. How many winners each item had. */
async function race(iii, scope, items = 60, sites = 8) {
  const winners = Array(items).fill(0)
  const since = performance.now()
  await Promise.all(
    Array.from({ length: sites }, async (_, site) => {
      for (let item = 0; item < items; item++) {
        const { swapped } = await call(iii, CAS, { scope, key: `item-${item}`, value: `site-${site}` })
        winners[item] += swapped
      }
    }),
  )
  return { calls: items * sites, 'items with one winner': winners.filter((won) => won === 1).length, 'items with more': winners.filter((won) => won > 1).length, ms: ms(since) }
}

/** The time of one call after the other, in microseconds. */
async function speed(iii, count = +(args.calls ?? 4000)) {
  const times = []
  for (let n = 0; n < count; n++) {
    const at = performance.now()
    await call(iii, CAS, { scope: 'speed', key: `k${n % 50}`, value: n, expected: null })
    times.push((performance.now() - at) * 1000)
  }
  times.sort((a, b) => a - b)
  const at = (share) => Math.round(times[Math.min(times.length - 1, Math.floor(times.length * share))])
  return { p50: at(0.5), p99: at(0.99), max: at(1) }
}

// ── 1. The same binary without a seal ───────────────────────────────────────
const from = performance.now()
const plain = worker(args.state, { III_URL: url })
await until('state registers', info)
await until('the check', async () => (await info()).proof?.claim, 2)
const quiet = ms(from)
let shown = await info()
assert.equal(shown.grade, 'declared')
assert.deepEqual(Object.values(await who('plain')), [false, true])
step('State runs on its own, with its proof: it works, and only its word says what it runs', {
  grade: shown.grade, 'who may call it': await who('plain'), 'why it is not proven': shown.proof.missing,
  'ms from its start until two checkers accepted its proof, with no other call': quiet,
})
const without = await speed(agents.declared)
await stop(plain)

// ── 2. Sealed, by a new engine: what the checkers said is kept ───────────────
await crash()
engine = startEngine()
await sleep(200)
await until('the engine', () => call(operator, 'engine::workers::list'), 25)
let run = await sealed(args.state)
await until('proven', async () => (await info()).grade === 'proven', 2)
const again = ms(run.since)
shown = await info()
assert.deepEqual(shown.proof.claim.effects, ['call state::on-changed', 'read state:Entry', 'write state:Entry'])
assert.deepEqual(Object.values(await who('sealed')), [true, true])
step('The same binary in a sealed run whose build Compose knows', {
  grade: shown.grade, 'who may call it': await who('sealed'), effects: shown.proof.claim.effects, laws: shown.proof.claim.laws,
  'checked by': shown.proof.checked_by, 'ms from its start until it is live': run.live, 'and until it is proven (the engine kept the answer)': again,
})

// ── 3. A race, under a grant that asks for proven ───────────────────────────
const won = await race(agents.proven, 'claims')
assert.equal(won['items with one winner'], 60)
step('Eight sites claim 60 items at once, through callers that accept only proven', won)

// ── 4. The first check, and calls meanwhile ─────────────────────────────────
await end(run)
await crash()
rmSync(join(folder, 'proofs'), { recursive: true })
engine = startEngine()
await sleep(200)
await until('the engine', () => call(operator, 'engine::workers::list'), 25)
run = await sealed(args.state)
// The caller connects to the new engine first: that is not what is measured.
await call(agents.declared, 'engine::workers::list')
const during = []
let checking = true
const calling = (async () => {
  for (let n = 0; checking; n++) {
    const at = performance.now()
    await call(agents.declared, CAS, { scope: 'during', key: `k${n % 50}`, value: n, expected: null })
    during.push((performance.now() - at) * 1000)
  }
})()
await until('proven', async () => (await info()).grade === 'proven', 2)
const proven = ms(run.since)
checking = false
await calling
during.sort((a, b) => a - b)
step('An engine that never saw the proof: State is live at once, and its grade rises when two checkers are done', {
  'ms until it is live': run.live, 'ms until it is proven': proven, 'grade at first': run.first.grade,
  'calls answered meanwhile': during.length, 'their p50 µs': Math.round(during[Math.floor(during.length / 2)]), 'their max µs': Math.round(during.at(-1) ?? 0),
})
const withProof = await speed(agents.declared)
const strict = await speed(agents.proven)
await end(run)

// ── 5. The Rust changed, and the proof did not ──────────────────────────────
run = await sealed(args.broken)
await until('the check', async () => (await info()).proof?.claim)
shown = await info()
assert.notEqual(shown.grade, 'proven')
assert.deepEqual(Object.values(await who('broken')), [false, true])
const stolen = await race(agents.declared, 'stolen')
step('A broken build with the same proof file: it registers and runs, and nobody who wants proven gets it', {
  grade: shown.grade, 'who may call it': await who('broken'), why: shown.proof.missing, 'the same race with it': stolen,
})
await end(run)

step('What the proof costs a call, in µs', { 'declared caller, no seal': without, 'declared caller, proven': withProof, 'proven caller, proven': strict })
if (args.json) writeFileSync(args.json, JSON.stringify(report, null, 2))
process.exit(0)
