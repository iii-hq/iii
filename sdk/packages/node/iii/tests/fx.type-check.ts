/**
 * Type-level test of `iii-sdk/fx`. Not executed at runtime (vitest only picks up
 * `*.test.ts`), but `tsc --noEmit` (run in CI) compiles it: each line marked
 * `@ts-expect-error` must fail, and the others must pass.
 */
import type {
  Call,
  Commutative,
  Config,
  Connect,
  Delete,
  Deterministic,
  Env,
  File,
  Fn,
  Folder,
  Fx,
  Get,
  Host,
  Idempotent,
  Memory,
  Post,
  Read,
  Table,
  Throws,
  Write,
} from '../src/fx'

type Pg = Host<'pg.internal', 5432>
type Feed = Host<Env<'FEED_URL'>>
type Redis = Host<Config<'adapter.config.redis_url', 'redis://localhost:6379'>>
type Orders = Table<Pg, 'orders'>
type Notes = Memory<'notes'>
type Drafts = Folder<'data/drafts'>
type Store = Folder<Config<'adapter.config.file_path', 'data/state'>>
type Pulled = File<Env<'PULLED_FILE', 'pulled.json'>>
type Save = Fn<'notes::save'>

// biome-ignore lint/correctness/noUnusedVariables: compile-only assertions
function fxTypingAssertions(value: number, handler: (x: number) => number) {
  void (value satisfies Fx<Write<Notes>>)
  void (value satisfies Fx<Read<Orders>>)
  void (value satisfies Fx<Delete<Drafts>>)
  void (value satisfies Fx<Write<Store>>)
  void (value satisfies Fx<Read<Pulled>>)
  void (value satisfies Fx<Get<Feed>>)
  void (value satisfies Fx<Post<Pg>>)
  void (value satisfies Fx<Connect<Redis>>)
  void (value satisfies Fx<Call<Save>>)
  void (handler satisfies Fx<Idempotent>)
  void (handler satisfies Fx<Commutative>)
  void (handler satisfies Fx<Deterministic>)
  void (handler satisfies Fx<Throws<'SOLD_OUT' | 'NOT_FOUND'>>)
  void (handler satisfies Fx<Idempotent & Throws<'NOT_FOUND'>>)
  // @ts-expect-error a code is a text
  void (handler satisfies Fx<Throws<404>>)

  // The value keeps its own type.
  const kept: number = value satisfies Fx<Write<Notes>>
  void kept

  // @ts-expect-error a host is not a resource
  void (value satisfies Fx<Write<Pg>>)
  // @ts-expect-error a resource is not a host
  void (value satisfies Fx<Get<Notes>>)
  // @ts-expect-error a number is not an effect
  void (value satisfies Fx<number>)
  // @ts-expect-error a folder path is a string, an Env or a Config
  void (value satisfies Fx<Read<Folder<{ path: 'data' }>>>)
  // @ts-expect-error a default is a string
  void (value satisfies Fx<Read<Folder<Config<'key', 42>>>>)
}
