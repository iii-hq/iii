// The effect types. In this demo each worker has a copy; the iii SDK would export them.
//
// `expression satisfies Fx<E>` says that the expression has the effect E.
// These are types only: Node removes them, so none of this is in the code that runs.

/** The env of the worker that has the address of a host. The type has the key, not the value. */
export interface Env<Key extends string = string> {
  env: Key
}

/** The key of the configuration of the worker that has the address, as `'carrier.url'`. */
export interface Config<Key extends string = string> {
  config: Key
}

/** Where the address of a host comes from: its name, an env, or the configuration. */
export type Address = string | Env | Config

/** A host that the worker connects to: a name and a port, or what has its address. */
export interface Host<From extends Address = Address, Port extends number = number> {
  host: From
  port: Port
}

/** A table of a store. The store is the host of the database. */
export interface Table<Store extends Host = Host, Name extends string = string> {
  store: Store
  table: Name
}
export interface Folder<Path extends string = string> {
  folder: Path
}
export interface File<Path extends string = string> {
  file: Path
}
/** Data that the worker keeps in its own memory. */
export interface Memory<Name extends string = string> {
  memory: Name
}
export type Resource = Table | Folder | File | Memory

/** A function of a worker. Codegen can make these from the catalog. */
export interface Fn<Id extends string = string> {
  function: Id
}

export interface Read<R extends Resource> {
  read: R
}
export interface Write<R extends Resource> {
  write: R
}
export interface Delete<R extends Resource> {
  delete: R
}
export interface Get<H extends Host> {
  get: H
}
export interface Post<H extends Host> {
  post: H
}
/** A connection with no HTTP: a database driver, SMTP, SFTP. */
export interface Connect<H extends Host> {
  connect: H
}
export interface Call<F extends Fn> {
  call: F
}
export type Effect =
  | Read<Resource>
  | Write<Resource>
  | Delete<Resource>
  | Get<Host>
  | Post<Host>
  | Connect<Host>
  | Call<Fn>

/**
 * A law says what a function leaves when it is called again, or in another order.
 * No test proves a law: it is the word of the author. It goes on the statement
 * that registers the function.
 */
export interface Idempotent {
  idempotent: true
}
export interface Commutative {
  commutative: true
}
export interface Deterministic {
  deterministic: true
}
export type Law = Idempotent | Commutative | Deterministic

/** `expression satisfies Fx<E>`: the expression has the effect or the law E. Any value satisfies it. */
export type Fx<E extends Effect | Law> = unknown
