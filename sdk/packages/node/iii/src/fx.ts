/**
 * Effect types: what a function does outside its own process.
 *
 * An author puts a type on each operation that touches the outside world, on the
 * line of that operation. The laws and the errors of a function go on the statement
 * that registers it:
 *
 * ```ts
 * import type { Config, Folder, Fx, Idempotent, Throws, Write } from 'iii-sdk/fx'
 *
 * type Store = Folder<Config<'adapter.config.file_path', 'data/state'>>
 *
 * await store.set(key, value) satisfies Fx<Write<Store>>
 * iii.registerFunction('state::set', set) satisfies Fx<Idempotent & Throws<'NO_SCOPE'>>
 * ```
 *
 * These are types only. Node removes them, so nothing of this module runs. The
 * compiler checks the type, and `fx::check` reads the line.
 *
 * @module
 */

export type { FxAllowedEffects, FxEffectSet, FxGrade, FxGrant, FxOptions } from './fx-env'

/** An environment variable of the worker. The type has the key, never the value. */
export interface Env<Key extends string = string, Default extends string | undefined = undefined> {
  env: Key
  /** The value that the worker uses when the variable does not exist. */
  default: Default
}

/** A key of the configuration of the worker, as `'adapter.config.redis_url'`. */
export interface Config<Key extends string = string, Default extends string | undefined = undefined> {
  config: Key
  /** The value that the worker uses when the key does not exist. */
  default: Default
}

/**
 * Where the address of a host comes from: the host itself, an environment
 * variable, or a key of the configuration. The value is always the whole address.
 */
export type Address = string | Env<string, string | undefined> | Config<string, string | undefined>

/**
 * Where the path of a folder or a file comes from: the path itself, an
 * environment variable, or a key of the configuration. The value is always the
 * whole path.
 */
export type Location = string | Env<string, string | undefined> | Config<string, string | undefined>

/** A host that the worker connects to. */
export interface Host<From extends Address = Address, Port extends number = number> {
  host: From
  port: Port
}

/** A table of a store. The store is the host of the database. */
export interface Table<Store extends Host = Host, Name extends string = string> {
  store: Store
  table: Name
}

/** A folder. The function reads or writes the files in it. */
export interface Folder<Path extends Location = Location> {
  folder: Path
}

/** One file. */
export interface File<Path extends Location = Location> {
  file: Path
}

/** Data that the worker keeps in its own memory. */
export interface Memory<Name extends string = string> {
  memory: Name
}

/** What a function reads, writes or deletes. */
export type Resource = Table | Folder | File | Memory

/** A function of a worker, for a call that the check cannot read. */
export interface Fn<Id extends string = string> {
  function: Id
}

/** Reads the resource `R`. */
export interface Read<R extends Resource> {
  read: R
}
/** Writes the resource `R`. */
export interface Write<R extends Resource> {
  write: R
}
/** Deletes the resource `R`. */
export interface Delete<R extends Resource> {
  delete: R
}
/** An HTTP GET to the host `H`. */
export interface Get<H extends Host> {
  get: H
}
/** An HTTP POST to the host `H`. */
export interface Post<H extends Host> {
  post: H
}
/** A connection with no HTTP to the host `H`: a database driver, SMTP, SFTP. */
export interface Connect<H extends Host> {
  connect: H
}
/** A call to the function `F`, only when the check cannot read its id. */
export interface Call<F extends Fn> {
  call: F
}

/** One of the effect types. */
export type Effect =
  | Read<Resource>
  | Write<Resource>
  | Delete<Resource>
  | Get<Host>
  | Post<Host>
  | Connect<Host>
  | Call<Fn>

/*
 * A law says what a function leaves when it is called again, or in another
 * order. `fx::check` tests it with the cases of the function: it repeats the calls
 * and compares.
 */

/** Two calls with one payload leave what one call leaves. */
export interface Idempotent {
  idempotent: true
}
/** Two calls leave the same in any order. */
export interface Commutative {
  commutative: true
}
/** One payload gives one result. */
export interface Deterministic {
  deterministic: true
}

/** One of the laws. */
export type Law = Idempotent | Commutative | Deterministic

/**
 * The errors of a function, by their codes: `Throws<'NOT_FOUND' | 'SOLD_OUT'>`.
 * They are in the interface that its callers read, and a case of `fx::check` that
 * ends with another one is an error.
 */
export interface Throws<Code extends string> {
  throws: Code
}

/**
 * `expression satisfies Fx<E>`: the operation has the effect `E`, or the
 * registration has the law or the errors `E`. Any value satisfies it.
 */
// biome-ignore lint/correctness/noUnusedVariables: the compiler checks the bound of E; the type has no value
export type Fx<E extends Effect | Law | Throws<string>> = unknown
