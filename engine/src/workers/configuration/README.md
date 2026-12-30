# configuration

Schema-validated, reactive registry of named configuration entries. Workers register their configuration ids with a JSON Schema, publish values that are validated against it, and the engine calls `configuration::on-updated` on every change so other workers observe it and react without polling.

The default `fs` adapter stores one YAML file per id under a configurable directory and watches it for external edits — manual edits surface as `configuration:updated` events the same way SDK calls do. The `bridge` adapter delegates to a remote III Engine and re-broadcasts its events into the local fan-out. Reads expand `${VAR:default}` placeholders against the live process env on every call, so env changes propagate without a worker restart.

`configuration` is engine-owned. Configure it under `engine.workers.configuration` in a managed
`worker-compose.yaml`; do not add it as a project container.

## Skills

Install the `configuration` agent skill for Claude Code, Cursor, and 30+ other agents:

```bash
npx skills add iii-hq/iii --full-depth --skill configuration
```

## Sample Configuration

```yaml
engine:
  workers:
    configuration:
      adapter:
        name: fs
        config:
          directory: ./config
```

## Configuration

| Field | Type | Description |
|---|---|---|
| `adapter` | Adapter | Adapter for configuration persistence. Defaults to `fs`. |

## Adapters

### fs

File-system adapter that stores one YAML file per configuration id and watches the directory for external edits.

```yaml
name: fs
config:
  directory: ./config
```

| Field | Type | Description |
|---|---|---|
| `directory` | string | Directory holding `<id>.yaml` files. Created on boot. Defaults to `./config`. |

The default location was previously `./data/configuration`. When running on the default `./config`, the adapter performs a one-time soft migration on boot: every `<id>.yaml` still in `./data/configuration` is moved across (logged at INFO). If a file with the same name already exists in `./config`, that file is **skipped with a WARNING** and the legacy copy is left untouched for you to reconcile. An explicit `directory:` override disables the migration.

External writes / edits / removals to the watched directory are debounced (500 ms) and replayed as `configuration:registered`, `configuration:updated`, or `configuration:deleted` events through the same fan-out as SDK calls. If a queued edit fails schema validation after `${VAR}` expansion, the engine logs a warning and skips it. If the watcher has already scanned a newer edit, the engine skips the older one and validates the newer one on its own.

### bridge

Forwards every `configuration::*` call to a remote III Engine via the iii-sdk and observes the remote engine's `configuration::on-updated`, so changes on the source engine are mirrored into the local fan-out.

```yaml
name: bridge
config:
  bridge_url: ${REMOTE_III_URL:ws://localhost:49134}
```

| Field | Type | Description |
|---|---|---|
| `bridge_url` | string | WebSocket URL of the remote III Engine. Defaults to `ws://localhost:49134`. |

The `bridge` adapter cannot delete configurations on the remote engine; delete them by operating on the remote engine directly.

`configuration::ensure` over the `bridge` is forwarded to the remote engine's own `configuration::ensure` — the original seed candidate is sent to the remote and the seed-vs-preserve decision is made at the authoritative engine, so a stale local cache can never overwrite an operator value on the remote engine. If the remote engine does not expose `configuration::ensure` (an older engine), the call fails closed with `ADAPTER_ERROR`; the bridge deliberately does **not** fall back to a legacy `configuration::register`, which would risk overwriting remote state.

## Writers

An optional `writers` list names the workers that may write an entry. The engine compares the caller's registered namespace and name separately. A bare name means the `default` namespace. The first `/` separates namespace and name. For example, `laptop/billing` names `billing` in `laptop`, while `default/laptop/billing` names `laptop/billing` in `default`. A namespace containing `/` cannot be represented.

```yaml config/billing.yaml
id: billing
name: Billing
description: Billing settings
value:
  currency: EUR
writers:
  - billing
  - laptop/billing
```

While an entry has `writers`, `configuration::register`, `configuration::ensure`, `configuration::set` (`flush: false` included) and `configuration::migrate` refuse a caller it does not name with `NOT_A_WRITER`. The check uses the caller of the current invocation. Calls without a recorded caller count as engine calls and are always allowed. This includes `EngineTrait::call`, even inside another operation. A recorded caller without a leased worker name, including a CLI name, is never a writer, except a worker that is replacing a running one (see below). An entry without `writers` takes every caller. An empty list lets no worker write it.

The list is only as strong as the names it relies on. A session can register any free name, including a listed one, and can take one over from a running worker of the same principal, unless its auth result limits it with `worker_names`. A listener without an auth function binds no names. Engine releases and prereleases without support for `worker_names` ignore it, and a standalone `rbac-proxy` that authenticates workers must enforce it itself. See [Worker Names](../worker/README.md#worker-names).

- **Setting them.** The call that creates an entry (`register` or `ensure`) sets its `writers`. In a call, `self` stands for the calling worker. The engine stores a qualified name outside `default`, and also in `default` when the name contains `/` or is literally `self` (`default/self`). A bare `self` in a file names no worker.
- **Right after connecting.** SDKs register a worker's name in the background. A write that depends on the name and arrives first returns `REGISTRATION_PENDING`. Retry it after a short delay. With `worker_name_conflict: wait`, this lasts until the connection that holds the name closes. For a connection that declares no namespace, the engine waits `registration_namespace_grace_ms` for the registration. A write that arrives later but still before the name returns `NOT_A_WRITER`, or `INVALID_WRITERS` for `self`. If the session may not use `default`, the wait has no time limit: it lasts until the worker registers.
- **Replacing a running worker.** A worker that replaces another through `engine::workers::handover` does not wait for the name: it writes under the name it is taking over as soon as the engine has its registration. Cancelling the handover does not undo what it wrote. Compose uses handovers for `--take-over` and `order: start-first`. The replaced worker keeps writing under that name until it disconnects.
- **Middleware.** On a listener with `middleware_function_id`, the check sees the worker that hosts the middleware, not the one that made the call. A listed worker is refused there, and `self` stores the middleware worker's name. Listing the middleware worker lets through every write it forwards, so don't list it.
- **Observers.** A write made through an observer counts as no listed worker's, because the observing worker chooses the function and the host of the observed function chooses the payload. On a listener with `middleware_function_id`, the check sees the middleware worker instead, as for a direct call. To write a listed entry, a listed worker calls the function directly.
- **Compose restarts.** For an entry that Compose manages directly, include its daemon as a writer, for example `laptop/compose` for a daemon in `laptop` or `compose` in `default`. Use the daemon's registered namespace and name. The project can have a different namespace. Without an explicit `config_name`, Compose calls `migrate` even if the legacy source is missing. It also writes a non-null merged value with `flush: false` even without a `config_override`. Either refusal stops startup.
- **Startup overrides.** A new list applies to subsequent writes. When `register` or `ensure` creates an entry, it keeps any earlier memory-only override active and stores the base value separately. To cover startup overrides, define the list in the entry's file before startup.
- **Changing them.** A later `register` or `ensure` that omits `writers` keeps the list. One that sends a list replaces it, and only a caller already in it may send one. If an existing entry has no list, the engine ignores a supplied list without validating it and logs a warning. An entry exists when the store holds it, a file is named for its id, or the watcher has scanned a file under another name that declares that id. Such a file added after startup counts once the watcher has scanned it. Add `writers` to the file to restrict that entry.
- **Unreadable edits.** If the watcher cannot read or parse a file, it keeps the cached entry and its writers. It uses the file's last known id, which may differ from the filename. Fix the file to resume updates or remove it to delete the entry. Saves go to the file named for the id. If the entry was loaded from a file with another name, the first save creates the named file, with any pending list edit, and leaves the other one in place. From then on, edit the named file. If two files declare the same id, the one named for the id wins. The other file's settings and `writers` apply if you remove the named file, or if it is broken at startup, so keep one file per id. At startup the adapter has no cached copy and skips the file with a warning. If no other file declares the id it is named for, writes to that id fail until you fix or remove the file, memory-only ones included. A broken file under another name protects nothing after a restart.
- **Malformed lists.** At startup and on file edits, the file adapter logs a warning naming the entry and loads `writers: []` if the field is present but is not a list of strings. For example, `writers: billing` allows no worker. Use `writers: [billing]` to allow that worker.
- **File edits.** A file edit's `writers` take effect when the watcher applies the edit. With a registered schema, the engine checks the value even when only the list changed. It skips an invalid edit and keeps the list already in force. A failed migration applies no pending edit to `writers`. Check `configuration::schema` to see the accepted list. A save preserves pending list edits on disk. After a persistent `set` corrects a rejected value, the watcher checks the saved list again. A conflicting replacement or a malformed list on disk makes the save fail with `ADAPTER_ERROR`, and so does an existing file the adapter cannot read or parse, even for entries without `writers`. Fix or remove that file, then save again. Avoid editing the file during a save.
- **`migrate`.** The caller must be a writer of each of the two entries that has `writers`. The destination takes the source's list, so that list must also name the worker that registers the destination. If both entries are in the store, a move that would add or remove `writers` on the destination returns `WRITERS_MISMATCH`.
- **Pending edits.** The store checks the caller (`NOT_A_WRITER`) and migration compatibility (`WRITERS_MISMATCH`) first. Once both checks pass, the file adapter compares `writers` on disk with the accepted lists. If either list differs, even for the same ID or a missing source, the adapter refuses the migration. When both files exist, it also checks that both have `writers` or both omit it, even if the store has yet to accept one file. Either refusal returns `ADAPTER_ERROR` without moving files or refreshing the store. Changes to values, metadata or schemas alone do not block migration.
- **Failed cleanup.** If the engine writes the destination but cannot archive the source, `migrate` returns `ADAPTER_ERROR`. The destination then already has the source's settings and `writers`, and both files remain. Check both entries before you retry.
- **Downgrades.** Engine releases and prereleases without support for `writers` neither enforce it nor keep it. They drop the list from the file the next time they save the entry, which includes its worker registering at startup. After upgrading again the entry is open, and `register` or `ensure` cannot restore the list. Copy the lists before downgrading, and put them back in the files before starting the newer engine.
- **Legacy files.** A source file can already contain the destination ID. If there is no separate source entry, the legacy file keeps priority only if its writer list matches the accepted destination list, including when both lists are absent. In the `default` namespace, Compose can move two older entries of a container to the same destination: the one with the hashed id, then the one named after the container key. If only one of them has `writers`, the second move can be refused after the first has finished, and the worker does not start. Before you restart, give both of them, and the destination if it exists, a list, or none of them.

`configuration::list` and `configuration::schema` show an entry's `writers` when it has them. With the `bridge` adapter, `register` and `ensure` discard a supplied list without validating it and log one warning per call, even when the local mirror is empty. The mirror keeps no list. Set `writers` on the engine that stores the entry. To allow forwarded writes, list `iii-configuration-bridge` on the remote entry. The bridge registers in `default`. The remote engine checks the bridge's name, not the original caller's, even for a migration that Compose requests through it. Listing the bridge therefore allows writes from every caller that may call these functions on the delegated engine. The bridge returns a refusal as `ADAPTER_ERROR` with the authority's message. Memory-only writes on the delegated engine stay local. The remote list does not apply to them.

## Functions

### `configuration::register`

Declare a configuration id with a JSON Schema, name, description, and optional initial value. Idempotent — re-registering replaces the schema, name, description, and metadata; the stored value is kept unless `initial_value` is supplied. Validates `initial_value` against `schema` before persisting. Fires `configuration:registered` on first registration or `configuration:updated` on subsequent calls.

Parameters: `id` (string), `name` (string), `description` (string), `schema` (object — JSON Schema), `initial_value` (any, optional), `metadata` (any, optional), `writers` (array of strings, optional; see [Writers](#writers))

Returns: the stored entry `{ id, name, description, schema, value, metadata, writers }` (`writers` only when set). Templates inside `value` are stored verbatim; expansion happens on read.

### `configuration::ensure`

Atomically ensure an id exists with a schema, name, description, and metadata, seeding `initial_value` **only when no non-null value is stored yet**. If a value already exists (including `false`, `0`, or `""` — these are real values, not "empty"), it is preserved verbatim and the candidate seed is ignored and never validated. Unlike `configuration::register`, `ensure` never overwrites a stored value, so it is the race-free way for one or many workers to seed a default — use it instead of read-then-`register`. When the seed *is* applied it is validated against `schema` exactly like `register` validates `initial_value`. Fires `configuration:registered` on first creation or `configuration:updated` when an existing entry is refreshed.

`register`, `ensure`, `set`, and `delete` are linearized per store (one engine process — the `fs` adapter's on-disk store), so with the `fs` adapter a seed can never clobber a concurrent `set` and two racing seeds resolve to a single winner without a lost write. This lock guards the LOCAL store only: with the `bridge` adapter the authoritative store is the remote engine and its own linearization applies (the local cache is a best-effort mirror), so `configuration::ensure` is decided remotely (see the `bridge` adapter above), never against the local cache. External direct edits to an `fs` file are surfaced by the directory watcher and reconciled into the in-memory cache against the adapter's CURRENT authoritative state under the write path's lock — a watcher event is a hint, not a trusted snapshot. The event is captured and queued before it is applied, so a newer local `register`/`ensure`/`set`/`delete` can commit in between; the reconcile re-reads the adapter and applies the event only while the adapter still holds the same document, so a stale event never reverts an internal write, a stale delete never drops a locally recreated entry, and a later edit waits for its own event (a failed authoritative read keeps the last-known cache rather than deleting). This matters because the watcher echo-suppresses a superseded edit, so no later corrective event would repair a cache a trusted-verbatim snapshot had reverted. Genuine concurrent external edits remain last-writer-wins. The `bridge` adapter's authority is the remote engine's ordered event stream, so its relayed events are applied directly, without a reconciling round-trip. Fan-out happens after each mutation commits, is suppressed for an external event a newer local mutation superseded, and is not strictly ordered across concurrent callers.

Parameters: `id` (string), `name` (string), `description` (string), `schema` (object — JSON Schema), `initial_value` (any, optional — the seed candidate), `metadata` (any, optional), `writers` (array of strings, optional; see [Writers](#writers))

Returns: `action` (one of `seeded`, `preserved`, `registered`) and `entry` (the stored `{ id, name, description, schema, value, metadata, writers }`, `writers` only when set). `seeded` means the candidate was installed; `preserved` means an existing value was kept; `registered` means the entry was created or refreshed with a null value because no seed was supplied.

### `configuration::set`

Replace the stored value for a registered id. Validates `value` against the registered schema. Fires `configuration:updated`.

Parameters: `id` (string), `value` (any)

Returns: `old_value` (any, or `null` if the entry had no prior value), `new_value` (any)

### `configuration::get`

Read one configuration by id.

Parameters: `id` (string), `raw` (boolean, optional — defaults to `false`)

Returns: `id` (string), `value` (any). When `raw` is `false`, `${VAR:default}` placeholders inside string fields are expanded against the live process env. When `raw` is `true`, the stored value is returned verbatim.

### `configuration::list`

Enumerate every registered configuration. Never returns the stored value — pair with `configuration::get` once you have the id you want.

Returns: `configurations` (array of `{ id, name, description, schema, metadata, writers }`, `writers` only when set), sorted lexicographically by `id`.

### `configuration::schema`

Read the schema, name, description, and metadata for one id without exposing the value.

Parameters: `id` (string)

Returns: `id` (string), `name` (string), `description` (string), `schema` (object), `metadata` (any, optional), `writers` (array of strings, optional)

### Error Codes

| Code | Meaning |
|---|---|
| `NOT_REGISTERED` | `set` was called against an id that has not been passed to `register` yet. |
| `INVALID_ID` | The id does not match `[a-z0-9_-]{1,64}` — the constraint applied so ids are safe filenames for the `fs` adapter. |
| `SCHEMA_INVALID` | The supplied value does not satisfy the registered JSON Schema. The error message lists each violation. |
| `SCHEMA_UNAVAILABLE` | `set` was called for an id whose schema is not yet known — the owning worker has not registered it this session. The `fs` adapter does not persist the schema, so it is absent until a worker re-registers after boot. |
| `NOT_FOUND` | `get` or `schema` was called against an id that is not registered. |
| `NOT_A_WRITER` | The entry names its writers and the caller is not one of them. The message names the entry. |
| `REGISTRATION_PENDING` | The write depends on the calling worker's name, and the worker has not finished registering. Retry the call. |
| `INVALID_WRITERS` | A writer has an empty namespace or name, or `self` has no representable leased worker name. |
| `WRITERS_MISMATCH` | The accepted entries show that the move would add or remove `writers` on the destination. |
| `ADAPTER_ERROR` | The adapter refused a conflicting file edit or could not complete the operation. A migration can report a cleanup failure after publishing its destination. |

## Engine-hosted source: `configuration::on-updated`

The engine calls `configuration::on-updated` when a configuration entry is registered, updated, or deleted — including external `fs` file edits and bridge-forwarded events from a remote engine — with the event as its input and output. It is a private function: only the engine calls it. Observe it to react to changes; filter on `input.id` and `input.event_type` to pick them.

### Configuration Event Payload

| Field | Type | Description |
|---|---|---|
| `type` | string | Always `"configuration"`. |
| `event_type` | string | `"configuration:registered"`, `"configuration:updated"`, or `"configuration:deleted"`. |
| `id` | string | The configuration id that changed. |
| `name` | string | The registered name at the time of the event. |
| `description` | string | The registered description. |
| `schema` | object | The registered JSON Schema. |
| `metadata` | any | Echoes the registered metadata; omitted when none was supplied. |

The payload never carries the value, which may hold secrets: read it with `configuration::get`. For the same reason, `configuration::get`, `set`, `register`, `ensure`, and `migrate` refuse observers (`NOT_OBSERVABLE`).

### Sample Code

```typescript
iii.registerFunction('stream::on-config-change', async ({ input: event }) => {
  console.log('Configuration changed:', event.event_type, event.id)
  const { value } = await iii.call({
    function_id: 'configuration::get',
    payload: { id: event.id },
  })
  console.log('New value:', value)
  return {}
})

iii.observe(
  {
    function_id: 'configuration::on-updated',
    filters: {
      'input.id': { $eq: 'iii-stream' },
      'input.event_type': { $eq: 'configuration:updated' },
    },
  },
  'stream::on-config-change',
)
```

Mutations that call it: `configuration::register` (`:registered` on first call, `:updated` on re-registration), `configuration::ensure` (`:registered` when it creates an entry, `:updated` when it refreshes one), `configuration::set` (`:updated`), and external `fs` create / edit / delete events. Reads (`configuration::get`, `configuration::list`, `configuration::schema`) do **not** call it.

## Usage Example: Migrating a Worker Off `config.yaml`

```typescript
import { registerWorker } from 'iii-sdk'

const iii = registerWorker('ws://localhost:49134')

// 1. Declare the schema once at startup.
await iii.call({
  function_id: 'configuration::register',
  payload: {
    id: 'iii-stream',
    name: 'Stream worker',
    description: 'Connection settings for the stream worker.',
    schema: {
      type: 'object',
      required: ['port'],
      properties: {
        port: { type: 'integer', minimum: 1, maximum: 65535 },
        host: { type: 'string' },
      },
    },
    initial_value: { port: 3112, host: '127.0.0.1' },
  },
})

// 2. Read the live value (placeholders expanded) anywhere you need it.
const { value } = await iii.call({
  function_id: 'configuration::get',
  payload: { id: 'iii-stream' },
})

// 3. Observe changes elsewhere — set/external-edit/bridge events all
//    arrive through the same source, which carries no value: read it again.
iii.registerFunction('stream::on-config-change', async ({ input: event }) => {
  const { value } = await iii.call({
    function_id: 'configuration::get',
    payload: { id: event.id },
  })
  console.log('Stream config now:', value)
  return {}
})

iii.observe(
  { function_id: 'configuration::on-updated', filters: { 'input.id': { $eq: 'iii-stream' } } },
  'stream::on-config-change',
)
```
