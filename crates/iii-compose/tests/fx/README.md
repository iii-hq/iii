# Replay fixtures of `fx::check`

Recorded runs of the boundary test of the demo (`validate.py check <worker>`).
`tests/fx_replay.rs` gives each run to the `Replay` driver and checks that
`fx::check` writes the same `effects.json` and `interface.json`, byte for byte.
`effects.json` has the bytes of the demo, with the later `not_seen` of `orders`.
`interface.json` is in the current format (`from` items, `build`, the wider
`source`): see "The current format" below.

## Files

One folder per worker:

| File | What it has |
|------|-------------|
| `observed.json` | What the driver gives back: the cases, the start of the target, the engine catalog, each run of a case (flows, files, mock requests, calls, coverage snapshot), the refusal, the calls of the target that no step took (`engine_left`: of the engine, for the seal warning; `after_last`: the others), the functions that the engine hosts (`hosted`). Also what compose and `cases.json` give to the target, its `source` and its `build`. |
| `scan.json` | The scan of the target, before the places are resolved. None for `http` (no source). |
| `project.json` | The other `path://` workers of the run (what compose gives to each, and its scan), and the `interface.json` of each dependency of the target: the file of the other fixture, and for `state` the file of the registry package. |
| `check.json` | Each type of the target with its place resolved, and the errors and warnings of the list. |
| `effects.json` | The list that the demo wrote. |
| `interface.json` | The interface that `fx::check` writes, in the current format. |

No worker source is here.

## Where the bytes come from

- Demo: `iii-effects-design` at `819a285` (`demo-boundary/`).
- Engine and sandbox adapter of the demo: `iii` at `fb11605` and `workers` at
  `1abfe93` (branch `demo/effects-boundary` in each).
- `orders`, `notes`, `stock`, `audit`: the source in the demo project. Their
  `interface.json` and `effects.json` are the files committed in the demo.
- `http`: the registry package `http` 0.23.6. Its `interface.json` and
  `effects.json` are the files committed in the demo.
- `state`: the source of `workers` at `26bcf11db` (with `crates/console-ui`,
  `crates/worker-paths` and `crates/config-client` of that commit, and
  `SKIP_UI_BUILD=1`), started as a `path://` worker in the demo project in
  place of the package. Its `interface.json` is the golden file of that
  commit. Nothing commits its `effects.json`: the file here is the one that
  run wrote.

Each run gave the expected `interface.json` and `effects.json` before its
dump was kept.

## The current format

A one-off step changed the files of the demo to the current format, with the
runs as they were:

- `observed.json`: `source` with the files of the source rule (the code, the
  manifests, the worker's lockfile, the Rust path crates), from the same
  commits; `"build": {}` (no worker has a `build` block); for `state`,
  `hosted`: `configuration::get` and `engine::workers::list`. Later, the
  `source` of `state` got `../crates/config-client/src/initialization.rs`,
  its `#[path]` module, with the hash of that file in the golden file of
  `workers`.
- `interface.json`: written by the replay. Against the demo's file: `by` became
  `from` (the owner of the item and its grade), the `call` items of a called
  function are there too, a call to an engine function has no `from` item, and
  `source` and `build` are new.
- `earned_by`, what the check did to know the effects, came later. `FX_REPLAY_BLESS=1` writes each
  `interface.json` again from the recorded run.
- `observed.json` of `audit`: without the caches that Python made at the start
  (57 files and folders): the driver leaves them out now.
- `observed.json`: the steps of the cases without their mocks came after all the others, as the check
  now runs them. The `total` of each place in the list stayed there: the last one is of the whole run.
- `project.json`: the interface of each other fixture, as above.
- `effects.json`, `check.json`, `scan.json`: no change.

Later the grade got a rule that the demo did not have: a function with an own
effect on a table of a host is at most `declared`, and the list says why in
`not_seen`. Only `orders` has such functions:

- `orders/effects.json`: `orders::get` and `orders::fulfil` went from
  `confirmed` to `declared`; `orders::create` was `declared` already. The three
  have `not_seen`, and the `note` of the list explains the key.
- `orders/interface.json` and `typed/interface.json`: the two grades.
- `generate/`: the grade in the comments of the two functions, and the hash of
  `orders/interface.json`.

Later the `grade` of an item became `evidence`, in each file with an item (also
in `seal/` and in `project.json`), and the `note` of the lists says so. The hash
of each interface in `generate/` is new.

The live check of `state` writes the bytes of `state/interface.json`.

## How to make them again

A dump variant of the demo's `validate.py` made them. It changes no step of
the check: it records what the check saw and writes the files above to a
folder in place of the worker folder. The variant stays with the demo, in the
design repository.

Run one check at a time: the demo uses fixed ports.

## The `fn` form

`crates/iii-fx-scan/tests/fixtures/workers/fn/` has the demo workers with `fn`
in place of the registration call. The forms of `orders` (TypeScript) and
`stock` (Go) keep each handler and each type on its line. `tests/fx_replay.rs`
reads each one as `fx::check` does (`read_target`, then `reads` with the
`name` of its `iii.worker.yaml` and the bindings of `project.json`), checks
that the scan is `scan.json`, and replays `observed.json` with it: the same
`effects.json` and `interface.json`. A second test registers
`orders::create2` in place of `orders::create`, as a build tool that renames
the function does, and expects the warning of the check.

## `typed`: schemas from TypeScript types

`typed/source/` is the TypeScript source of a few `orders` functions with
plain types (the types of the spec's example, one file importing another).
`tests/fx_replay.rs` scans it, gives its schemas to the plan of the recorded
`orders` run, and checks `typed/interface.json` byte for byte: each function
that registered no schema in the run gets the schemas of its handler's types.
`FX_TYPED_BLESS=1 cargo test -p iii-compose --test fx_replay` writes the file
again.

`typed/fn/` is the same functions in the `fn` form, for the worker `orders`:
the scan gives the same schemas, and the replay writes the same
`typed/interface.json`. Its last `fn`, an arrow with no `function_id`, has an
id that the scan does not know: no schema, and no ERROR.

`fn-e2e/orders/` is a worker for the end to end of the same chain with real
processes: `engine/tests/fx_fn_e2e/`, in the `fx_generate_e2e` binary. It has
`fn(create)` (the id comes from `name: "orders"`) and an arrow with
`function_id`, plain types and no schema. Its `iii-sdk` is `link:../iii-sdk`:
the test puts a link to the Node SDK of this tree there. The test runs
`fx::check` on a copy with the worker on the host, then the worker on an
engine of this build, with and without the `interface.json` that the check
wrote.

## `postgres-e2e`: tables on a test Postgres

`postgres-e2e/orders-pg/` is a worker with one function per answer of `fx::check` about a table. Its
`cases.json` has a `postgres` fixture, and `cases/orders.sql` makes the table, the rows and the login.

| Function | Its type | What its case does | Grade |
|----------|----------|--------------------|-------|
| `get-that-deletes` | `Read` | Deletes the order. | `unknown`, with an ERROR |
| `get-injectable` | `Read` | Reads the order. The id is in the text of the SQL, and no case has a crafted one. | `confirmed`: the documented limit |
| `put` | `Write` | Adds an order. | `confirmed` |
| `delete` | `Delete` | Deletes an order. | `confirmed` |
| `delete-nothing` | `Delete` | Finds no order. | `declared` |
| `purge` | None | Deletes an order, on the connection that the start opened. | `unknown`, with an ERROR |
| `ping` | None | `SELECT 1`: a statement with no table. | `confirmed`, with no effect |

`postgres-e2e/usual-pg/` does the usual work of a worker, one time with node-postgres (`src/pg.ts`) and
one time with postgres.js (`src/js.ts`): each of these functions is `confirmed`. The functions of
`src/hidden.ts` show nothing in the rows, or less than they do, and none is `confirmed`.

- `tests/fx_databases.rs` scans the source of `orders-pg` and checks each grade on runs that carry what the database
  saw (`databases` of a step), and the other cases of the rule.
- `cargo test -p iii --test fx_check_postgres -- --ignored --nocapture --test-threads 1` runs
  `fx::check` of this worker and of `usual-pg` in microVMs, with their Postgres, and checks each grade. It also checks what
  a step says about each kind of statement, and a client that tries to hide its work. It needs KVM or
  HVF, the network and `III_FX_SANDBOX_ADAPTER`.
- `postgres-e2e/dump.sql` is a file of `pg_dump --restrict-key=fixed` 17.12, not changed by hand. A text in it has the
  key of the dump: the unit tests and the live test check that this text stays.
- `node --test postgres-e2e/attacks.test.mjs` (Node 22.18 or later) runs the code of the worker (`src/orders.ts`) with the
  setup of its cases on a real Postgres, with no engine: what each function does, the crafted id of
  `get-injectable`, and what a login and a read-only transaction stop. It starts the server in a
  container (`docker` or `podman`, an image pinned by its digest) and installs `pg` in a copy of the
  worker. With no container tool it skips each test and says so. `PG_ADDRESS=<host:port>` and
  `PGPASSWORD` give it an empty server in place of the container. The ignored test of
  `fx_databases.rs` runs it too.

## `peer-e2e`: a worker with a second one of itself

`peer-e2e/mirror/` uses the store of a second `mirror`, on another engine: its `cases.json` has a `peer`
fixture.

| Function | What it shows | Grade |
|----------|---------------|-------|
| `get` | The peer runs the last line of the function, and no case does. | `declared`; with a case that runs the line, `confirmed` |
| `ask` | The case passes only when the peer answers, with its own configuration. | `confirmed` |
| `word` | A mock on the engine of the peer answers bad data in the first run of the case, and the peer answers in the second one. | `confirmed`: only the mock runs one of its lines |
| `silent` | It asks the store on the connection of the start, with no type. | `unknown`, with an ERROR |
| `later` | The peer sends an event 200 ms after the answer, and the event writes a file: it is of this case. | `unknown`, with an ERROR |
| `after` | The event does not reach the case after it. | `declared` for the use of `silent`, which can be late work of it; with no case of `silent`, `confirmed` |

At its start the peer also writes a file, calls a function that the engine refuses, calls a function that
nobody has, and registers three functions more: the check of `mirror` says none of it.

`cargo test -p iii --test fx_check_peer -- --ignored --nocapture --test-threads 1` runs `fx::check` on it
in microVMs. It needs KVM or HVF, the network and `III_FX_SANDBOX_ADAPTER`.

## `service-e2e`: servers from an image

Four workers whose `cases.json` has `service` fixtures. The check counts connections and bytes, so no grade
depends on the protocol.

`service-e2e/notes-redis/` has one function per answer, on two connections to Redis that the start opens:

| Function | Its type | What its case does | Grade |
|----------|----------|--------------------|-------|
| `put`, `get`, `expire` | `Connect` | A command. `get` runs also with Redis `down`. | `confirmed` |
| `read-table` | `Read` of a table | A command. | `declared`: a service shows no table |
| `length` | None | Nothing of Redis. | `confirmed`, when no use is unclear |
| `remove-untyped` | None | A command (`cases/untyped.json`). | `unknown`, with an ERROR; `length` is `declared` |
| `remove-later` | None | A command 0.7 s after its answer, in the case of `length` (`cases/late.json`). | not `confirmed`; `length` is `unknown` |
| `remove-silently` | None | A command on a connection that ended with a `down` (`cases/down.json`), or that comes after it (`cases/after-down.json`). The client refuses it by itself, and the function hides the error. | `unknown`, with an ERROR: the run with Redis up shows the use |
| `remove-unread` | None | The same with a client that does not look at the end (`cases/untyped.json`). | `unknown`, with an ERROR |
| `wait-expired` | None | Waits for a message of the server (`cases/message.json`). | `declared` |

`service-e2e/shop/` uses `mysql2` over TLS and `amqplib`: each function is `confirmed`. With the heartbeat of
RabbitMQ (`cases/heartbeat.json`), the function with no type is not. `service-e2e/tunnel/` has a Redis behind an SSH server.
`service-e2e/api/` sends a GET and a POST, each with the type `Get`, to an HTTP server: both are `confirmed`, with a warning.

- `tests/fx_databases.rs` checks the rule on recorded runs.
- `cargo test -p iii --test fx_check_service -- --ignored --nocapture --test-threads 1` runs each check in microVMs. It
  also has an image that looks for a way out of its VM, and images that cannot serve. It needs KVM or HVF, the network
  and `III_FX_SANDBOX_ADAPTER`.

## `faults-e2e`: operations that the check makes fail

A worker whose `cases.json` has `fails` and `before`. The check runs the cases two times, first without them:

| Function | What the check does | Grade |
|----------|---------------------|-------|
| `notes-py::put` | `rename` fails with `ENOSPC` | `confirmed`: it has a type of the file |
| `notes-py::get` | `read` fails with `EIO`; the check writes the file before a call | `confirmed` |
| `notes-py::size` | `start_thread` fails with `EAGAIN` | `declared`: no type is of a thread, so its line for the error does not count |

`cargo test -p iii --test fx_check_faults -- --ignored --nocapture --test-threads 1` checks it in a microVM and in
a jail. Each check writes the `interface.json` of the folder byte for byte, on x86_64 and on aarch64.
`FX_FAULTS_BLESS=1` writes it again. `in_a_vm` or `in_a_jail` at the end runs one of the two.

## `fx::generate`

`tests/fx_generate.rs` makes a project of the six interfaces above (`http` as a
package in `.iii/workers/http/`, the others as `path://` folders) and calls
`fx::generate target=javascript` on it.

| Folder | What it has |
|--------|-------------|
| `generate/javascript/` | The library that the call writes for the six workers, byte for byte. |
| `generate/consumer/` | A TypeScript project that uses the library: `typed.ts` compiles, `wrong.ts` must not, `run.mjs` runs the calls in Node with a real client of the Node SDK of this tree, on a fake engine: no resolver of the test. The test adds `each.ts`, a call of each public function. |

`FX_GENERATE_BLESS=1 cargo test -p iii-compose --test fx_generate` writes
`generate/javascript/` again. The two tests that run `tsc` and `node` are
ignored (the second one: calls named `calls` and `currentClient`, the names of
module bindings); they need `pnpm install` at the root of the repository, and
the first one builds the Node SDK (`pnpm --filter iii-sdk... run build`):
`cargo test -p iii-compose --test fx_generate -- --ignored`.

`engine/tests/fx_test_version_e2e/`, in the `fx_generate_e2e` binary, puts
`state/interface.json` in the package of a test version of `state` on a stub
registry. The `state.js` and `state.d.ts` that it generates from that package
must have the bytes of `generate/javascript/`, but the header line with the
path of the file.

`tests/fx_generate_writers.rs` calls `fx::generate` with `target=rust`,
`python` and `go` on the same six interfaces; its Rust workers take
`iii-sdk = "0.28"` and its Go worker the Go SDK `v0.28.0-rc.4`, so the golden
files do not change with the version of this tree.

| Folder | What it has |
|--------|-------------|
| `generate/rust/` | The crate `worker-clients`, byte for byte. |
| `generate/python/` | The package `worker_clients`, byte for byte. |
| `generate/go/` | The module `worker-clients`, byte for byte. |

`FX_GENERATE_BLESS=1 cargo test -p iii-compose --test fx_generate_writers`
writes them again. Three tests are ignored: each builds a consumer of a library
with the SDK of this tree (`rustfmt --check`, `cargo build`, `cargo clippy`;
`uv`, `mypy --strict`; `gofmt -l`, `go vet`, `go build`). With
`III_FX_ENGINE_URL=ws://127.0.0.1:49199` (the SDK test engine) each consumer
also calls `state::set` and `state::get` through its library:
`cargo test -p iii-compose --test fx_generate_writers -- --ignored`.
`III_FX_SCRATCH` and `III_FX_CARGO_TARGET` keep the consumers and their build
between the runs.

`tests/fx_round_trip.rs` checks that the scan of `fx::check` reads each call of
the library as its function id. For each target it calls `fx::generate` on
fixture interfaces (multi-part ids, `-` and `_`, keyword parts, names that
Python reads in NFKC), reads the name and the id of each call from the
generated files, writes a worker that makes each call with the client of the
code that runs and with a given client, and scans that worker as `fx::check`
does. It also checks that the writers refuse the names that they must refuse.

## `fx::seal`

`seal/` has one file per case of the seal compiler. Each file
gives the input (an interface, or `interface_file` of a worker in this folder,
or `interface_text`, or `interface_state`: `absent` or `unreadable`; and
`provenance`, `ceiling`, `env`, `config`, `grant_config` (the configuration
without the stored value, which a grant key must read the same; default:
`config`), `operator_config` (the override of the compose file alone),
`compose_dir`, `home`, `library`, `protected`) and
`expected`: the seal, or every diagnostic. Inputs left out take the defaults in
`tests/fx_seal.rs`.

`tests/fx_seal.rs` compiles each case and compares. It also checks that no
output holds the text `CANARY` (the cases put it in values that a diagnostic
must not show), that the order of functions and items does not change the
answer (the diagnostics of an item move with its index), and that each seal
passes the validation of the sandbox contract.
`III_SEAL_BLESS=1 cargo test -p iii-compose --test fx_seal` writes the digest of
a case whose `expected` has `sha256:pin`, only when the rest of it matches.
