import { mkdirSync, mkdtempSync, realpathSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { afterAll, describe, expect, it } from 'vitest'
import { findManifest, manifestName } from '../src/manifest'

describe('manifestName: the top-level `name` of iii.worker.yaml', () => {
  it.each([
    ['a plain scalar', 'iii: v1\nname: orders\nlanguage: typescript\n', 'orders'],
    ['a double-quoted scalar', 'name: "orders"\n', 'orders'],
    ['a single-quoted scalar', "name: 'orders'\n", 'orders'],
    ['a comment after a plain scalar', 'name: orders # the worker\n', 'orders'],
    ['a comment after a quoted scalar', 'name: "orders"   # the worker\n', 'orders'],
    ['a `#` with no space before it is in the scalar', 'name: orders#1\n', 'orders#1'],
    ['a name with a `.`', 'name: acme.orders\n', 'acme.orders'],
    ['spaces before the colon', 'name   :   orders\n', 'orders'],
    ['CRLF line ends', 'iii: v1\r\nname: orders\r\n', 'orders'],
    ['a BOM', '﻿name: orders\n', 'orders'],
    ["a `''` in a single-quoted scalar", "name: 'it''s'\n", "it's"],
    ['an escape in a double-quoted scalar', 'name: "or\\u0064ers"\n', 'orders'],
    ['the first top-level `name`', 'name: orders\nname: other\n', 'orders'],
  ])('takes %s', (_case, text, name) => {
    expect(manifestName(text)).toBe(name)
  })

  it.each([
    ['a nested `name:` only', 'iii: v1\nruntime:\n  name: node\n'],
    ['a nested `name:` before none', 'scripts:\n  name: build\n\tname: tab\n'],
    ['no `name`', 'iii: v1\nlanguage: rust\n'],
    ['an empty value', 'name:\n  first: x\n'],
    ['a comment as the value', 'name: # none\n'],
    ['a block scalar', 'name: |\n  orders\n'],
    ['a flow collection', 'name: [orders]\n'],
    ['an unclosed quote', 'name: "orders\n'],
    ['text after a closing quote', 'name: "orders" x\n'],
    ['a key that only starts with `name`', 'names: orders\nname_x: y\n'],
    ['no space after the colon', 'name:orders\n'],
  ])('takes nothing from %s', (_case, text) => {
    expect(manifestName(text)).toBeUndefined()
  })

  it('takes the top-level key after a nested one', () => {
    expect(manifestName('runtime:\n  name: node\nname: orders\n')).toBe('orders')
  })
})

describe('findManifest: the nearest iii.worker.yaml at or above a folder', () => {
  const root = realpathSync(mkdtempSync(join(tmpdir(), 'iii-manifest-')))
  afterAll(() => rmSync(root, { recursive: true, force: true }))

  it('finds the manifest of the folder, then of a folder above', () => {
    const worker = join(root, 'orders')
    mkdirSync(join(worker, 'src', 'handlers'), { recursive: true })
    writeFileSync(join(worker, 'iii.worker.yaml'), 'iii: v1\nname: orders\n')
    expect(findManifest(worker)).toEqual({ path: join(worker, 'iii.worker.yaml'), name: 'orders' })
    expect(findManifest(join(worker, 'src', 'handlers'))).toEqual({
      path: join(worker, 'iii.worker.yaml'),
      name: 'orders',
    })
  })

  it('takes the nearest one', () => {
    const outer = join(root, 'outer')
    const inner = join(outer, 'inner')
    mkdirSync(inner, { recursive: true })
    writeFileSync(join(outer, 'iii.worker.yaml'), 'name: outer\n')
    writeFileSync(join(inner, 'iii.worker.yaml'), 'name: inner\n')
    expect(findManifest(inner)?.name).toBe('inner')
  })

  it('gives the path with no name when the manifest has none', () => {
    const dir = join(root, 'nameless')
    mkdirSync(dir, { recursive: true })
    writeFileSync(join(dir, 'iii.worker.yaml'), 'iii: v1\n')
    expect(findManifest(dir)).toEqual({ path: join(dir, 'iii.worker.yaml'), name: undefined })
  })

  it('gives nothing with no manifest, or no folder', () => {
    const dir = join(root, 'none', 'deep')
    mkdirSync(dir, { recursive: true })
    expect(findManifest(dir)).toBeUndefined()
    expect(findManifest(undefined)).toBeUndefined()
  })

  it('does not take a folder named iii.worker.yaml', () => {
    const dir = join(root, 'folder')
    mkdirSync(join(dir, 'iii.worker.yaml'), { recursive: true })
    expect(findManifest(dir)).toBeUndefined()
  })
})
