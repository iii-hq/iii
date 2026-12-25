import assert from 'node:assert/strict'
import { execFileSync, spawnSync } from 'node:child_process'
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { test } from 'node:test'
import { fileURLToPath } from 'node:url'
import { catalog } from './catalog.mjs'
import { registerClips } from './test/worker.mjs'

const path = (name) => fileURLToPath(new URL(name, import.meta.url))
const read = (file) => readFileSync(file, 'utf8')
const clips = () => JSON.parse(read(path('test/clips.json')))

function generate(t, batch = clips()) {
  const dir = mkdtempSync(join(tmpdir(), 'worker-contracts-'))
  t.after(() => rmSync(dir, { recursive: true, force: true }))
  const source = join(dir, 'catalog.json')
  writeFileSync(source, JSON.stringify(batch))
  const cli = [path('generate.mjs'), source, dir]
  execFileSync(process.execPath, cli)
  return { dir, cli }
}

test('one batch matches all four golden contracts regardless of discovery order', (t) => {
  const batch = clips()
  batch.functions.reverse()
  const { dir, cli } = generate(t, batch)
  for (const name of ['workers.ts', 'Workers.swift', 'Workers.kt']) {
    assert.equal(read(join(dir, name)), read(path(`test/golden/${name}.golden`)))
  }
  assert.equal(
    read(join(dir, 'workers.browser.ts')),
    read(join(dir, 'workers.ts')).replace("'iii-sdk'", "'iii-browser-sdk'").replace('SDK.IIIClient', 'SDK.ISdk'),
  )
  execFileSync(process.execPath, [...cli, '--check'])
  rmSync(join(dir, 'Workers.kt'))
  assert.equal(spawnSync(process.execPath, [...cli, '--check']).status, 1)
  writeFileSync(join(dir, 'Workers.kt'), 'stale')
  const result = spawnSync(process.execPath, [...cli, '--check'], { encoding: 'utf8' })
  assert.equal(result.status, 1)
  assert.match(result.stderr, /Stale generated file: Workers.kt/)
  assert.equal(read(join(dir, 'Workers.kt')), 'stale')
})

test('no literal defaults, examples, metadata or stream credentials appear in generated files', (t) => {
  const batch = clips()
  const open = batch.functions[0]
  const marker = 'DO_NOT_EMIT'
  open.metadata = { marker }
  open.request_schema.properties.clip_id.default = marker
  open.response_schema.description = marker
  open.response_schema.examples = [marker]
  open.response_schema.definitions.InputStream.properties = { access_key: { type: 'string', default: marker } }
  const { dir } = generate(t, batch)
  for (const name of ['workers.ts', 'workers.browser.ts', 'Workers.swift', 'Workers.kt']) {
    assert.doesNotMatch(read(join(dir, name)), /DO_NOT_EMIT|access_key/)
  }
})

test('identify unavailable functions without requiring a namespace or copying unknown error text', () => {
  for (const [error, reason] of [
    ['forbidden', 'forbidden'],
    ['not_found', 'not_found'],
    ['DO_NOT_EMIT', 'unavailable'],
  ]) {
    const batch = clips()
    batch.functions.push({ function_id: 'clips::gone', error })
    assert.throws(() => catalog(batch), { message: `clips::gone: ${reason}` })
  }
  const batch = clips()
  delete batch.functions[1].namespace
  assert.throws(() => catalog(batch), { message: 'clips::on-ready: Invalid namespace' })
})

test('reject missing contracts, ambiguous names, unrepresentable schemas and source injection', () => {
  for (const mutate of [
    (entry) => {
      entry.function_id = 'bad::"name'
    },
    (entry) => {
      entry.namespace = 'bad$namespace'
    },
    (entry) => {
      delete entry.request_schema
    },
    (entry) => {
      delete entry.response_schema
    },
    (entry) => {
      entry.request_schema.properties['bad\nkey'] = { type: 'string' }
    },
    (entry) => {
      entry.response_schema['x-iii-error-codes'] = ['ERR"']
    },
    (entry) => {
      entry.response_schema.definitions.InputStream['x-iii-stream'] = 'unknown'
    },
    (entry) => {
      entry.request_schema = { $ref: 'https://example.invalid/schema' }
    },
    (entry) => {
      entry.request_schema = { $ref: '#/$defs/a', $defs: { a: { $ref: '#/$defs/a' } } }
    },
    (entry) => {
      entry.request_schema = { type: 'object', oneOf: [] }
    },
    (entry) => {
      entry.request_schema.required.push('missing')
    },
    (entry) => {
      entry.function_id = 'clips::on_ready'
    },
  ]) {
    const batch = clips()
    mutate(batch.functions[0])
    assert.throws(() => catalog(batch))
  }
})

test('reject free-form objects but keep explicitly empty records', (t) => {
  const batch = clips()
  const request = batch.functions[0].request_schema
  for (const schema of [{ type: 'object' }, { type: 'object', properties: {} }]) {
    request.properties.options = schema
    assert.throws(() => catalog(batch), /Free-form object/)
  }
  request.properties.options = { type: 'object', additionalProperties: false }
  const { dir } = generate(t, batch)
  assert.match(read(join(dir, 'workers.ts')), /ClipsOpenInputOptions = Record<string, never>/)
  assert.match(read(join(dir, 'Workers.swift')), /struct ClipsOpenInputOptions: Codable/)
  assert.match(read(join(dir, 'Workers.kt')), /@Serializable class ClipsOpenInputOptions/)
})

test('distinguish optional records from streams and reject ambiguous schema wrappers', () => {
  const batch = clips()
  const schema = batch.functions[0].request_schema
  schema.$defs = { Chapter: { type: 'object', properties: { label: { type: 'string' } } } }
  schema.properties.chapter = { anyOf: [{ type: 'null' }, { $ref: '#/$defs/Chapter' }] }
  const open = catalog(batch).find((fn) => fn.id === 'clips::open')
  const chapter = open.records.find((r) => r.name === 'ClipsOpenInput').fields.find((f) => f.key === 'chapter')
  assert.equal(chapter.type.kind, 'record')
  assert.equal(chapter.type.nullable, true)
  for (const unsupported of [
    { type: 'object', properties: { direction: { type: 'string', const: 'read' } } },
    { anyOf: [{ type: 'string' }, { type: 'number' }] },
    { allOf: [{ $ref: '#/$defs/Chapter' }, { type: 'object' }] },
    { type: ['string', 'number', 'null'] },
  ]) {
    schema.properties.chapter = unsupported
    assert.throws(() => catalog(batch))
  }
  delete schema.properties.chapter
  schema.required.push('preview')
  assert.throws(() => catalog(batch), /Only optional properties may be nullable/)
})

test('keep SDK and engine refusals out of worker classifiers', () => {
  const codes = [
    'NOT_FUNCTION_OWNER',
    'OBSERVER_NOT_FOUND',
    'OBSERVER_NOT_ACTIVE',
    'OVERFLOW',
    'LOOP_GUARD',
    'TIMEOUT',
    'UNKNOWN',
    'UNSUPPORTED',
    'FORBIDDEN',
    'UNAUTHENTICATED',
    'STREAM_ABORTED',
    'STREAM_CLOSED',
    'STREAM_IN_USE',
    'STREAM_NOT_ALLOWED',
    'INVALID_ARGS',
    'INVALID_FILTER',
    'LOCAL_DEPTH_EXCEEDED',
    'OBSERVE_REJECTED',
    'OWNER_TIMEOUT',
    'UNOBSERVED',
    'FUNCTION_NAMESPACE_CONFLICT',
    'WORKER_NAMESPACE_CONFLICT',
  ]
  for (const code of codes) {
    const batch = clips()
    batch.functions[0].response_schema['x-iii-error-codes'].push(code)
    assert.throws(() => catalog(batch), /reserved error code/, code)
  }
})

test('check the delivered observation before exposing typed input', async (t) => {
  const batch = clips()
  batch.functions.push({
    function_id: 'type::error',
    namespace: 'default',
    private: true,
    request_schema: { type: 'string' },
  })
  const { dir } = generate(t, batch)
  const input = { clip_id: 'one', labels: ['inbox'] }
  const event = { function_id: 'clips::on-ready', namespace: 'default', status: 'success', input }
  for (const file of ['workers.ts', 'workers.browser.ts']) {
    const { ClipsOnReady } = await import(join(dir, file))
    assert.equal(ClipsOnReady.event(event).input, input)
    for (const wrong of [
      { ...event, function_id: 'clips::other' },
      { ...event, namespace: 'other' },
      { ...event, status: 'error' },
      { ...event, input: null },
      { ...event, input: undefined },
      { input },
      null,
    ]) {
      assert.throws(() => ClipsOnReady.event(wrong), /Unexpected observation/)
    }
  }
})

test('never type observed streams as live handles', (t) => {
  const batch = clips()
  const open = batch.functions[0]
  delete open.observable
  open.request_schema.properties.sink = { type: 'object', 'x-iii-stream': 'write' }
  const { dir } = generate(t, batch)
  assert.match(read(join(dir, 'workers.ts')), /sink\?: SDK.OutputStream/)
  for (const name of ['workers.ts', 'workers.browser.ts', 'Workers.swift', 'Workers.kt']) {
    assert.doesNotMatch(read(join(dir, name)), /ClipsOpenEvent/)
  }
})

test('a new worker registers the catalog used by Node and browser callers', async (t) => {
  const { dir } = generate(t)
  const batch = clips()
  const handlers = new Map()
  const client = {
    registerFunction(id, handle, options) {
      const registration = { handle, options }
      handlers.set(id, registration)
      return {
        onObservationMatch(match) {
          registration.match = match
        },
      }
    },
    async call({ function_id, payload }) {
      return handlers.get(function_id).handle(payload)
    },
    observe(source, target) {
      return { source, target }
    },
  }
  class InvocationError extends Error {
    constructor({ code, message }) {
      super(message)
      this.code = code
    }
  }
  const emit = registerClips(client, { InputStream: { from: (bytes) => bytes }, InvocationError }, batch)
  assert.equal(handlers.get('clips::open').options.response_format, batch.functions[0].response_schema)
  assert.equal(handlers.get('clips::on-ready').options.args_format, batch.functions[1].args_format)
  for (const file of ['workers.ts', 'workers.browser.ts']) {
    const { ClipsOpen, ClipsOnReady } = await import(join(dir, file))
    const event = await emit({ clip_id: 'one', labels: ['inbox'] })
    const { source, target } = ClipsOnReady.observe(client, 'app::accept', { folder: 'inbox' })
    assert.equal(target, 'app::accept')
    assert.deepEqual(source, {
      function_id: 'clips::on-ready',
      namespace: 'default',
      args: { folder: 'inbox' },
      capture: ['input'],
    })
    assert.equal(handlers.get(source.function_id).match(source, { input: event }), true)
    const result = await ClipsOpen.call(client, event)
    assert.deepEqual([...result.audio], [1, 2, 3])
    await assert.rejects(ClipsOpen.call(client, { clip_id: 'missing' }), (e) => ClipsOpen.failure(e) === 'CLIP_MISSING')
    assert.equal(ClipsOpen.failure({ code: 'UNKNOWN' }), undefined)
  }
})

test('a single schema edit reaches every consumer and invalidates the previous output', (t) => {
  const { dir, cli } = generate(t)
  const batch = clips()
  batch.functions[0].request_schema.properties.duration = { type: 'number' }
  batch.functions[0].request_schema.required.push('duration')
  writeFileSync(cli[1], JSON.stringify(batch))
  assert.equal(spawnSync(process.execPath, [...cli, '--check']).status, 1)
  execFileSync(process.execPath, cli)
  for (const name of ['workers.ts', 'workers.browser.ts', 'Workers.swift', 'Workers.kt']) {
    assert.match(read(join(dir, name)), /duration.?: (number|Double)/)
  }
})
