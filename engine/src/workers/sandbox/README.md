# iii-sandbox

Spawn ephemeral microVMs from worker code. The router serves 16 `sandbox::*` functions — 4 lifecycle ops, 10 filesystem ops, the one-shot `sandbox::run`, and `sandbox::catalog::list` — every one called with `iii.call()`. Each sandbox boots in a few hundred milliseconds, runs commands isolated from the host, and is reaped when idle. The overlay filesystem is discarded on stop.

> **Implementation:** `engine/src/workers/sandbox/`. The engine's built-in sandbox router. It
> registers every `sandbox::*` function in the `default` namespace and forwards each call,
> unchanged, to the bound sandbox adapter worker (`sandbox-libkrun` by default). See
> [Binding](#binding).

**Use it for:** running untrusted code, AI-agent tool calls, one-shot scripts, per-request isolation.

**Don't use it for:** long-lived services (use a regular worker), durable stateful tasks (overlay is wiped on stop).


## Agent Quickstart

If you are an AI agent calling `sandbox::*`, start here. Two paths:

### One-call workflow (recommended): `sandbox::run`

Boots a VM, drops your code in `/tmp/run.{ext}`, runs the interpreter, captures
stdout/stderr, and stops the VM. One call, one response.

```json
{
  "function_id": "sandbox::run",
  "payload": {
    "image": "node",
    "code": "console.log('hello from sandbox')",
    "lang": "node"
  }
}
```

`lang` accepts `"node"`, `"python"`, `"shell"`, or a custom interpreter binary path.
Pass `keep_sandbox: true` if you want to keep the VM alive to inspect afterwards.

### Surgical workflow: `sandbox::create` -> `sandbox::fs::write` -> `sandbox::exec` -> `sandbox::stop`

Use this when you need fine-grained control over multiple operations on one sandbox.

```json
// 1. boot
{ "function_id": "sandbox::create", "payload": { "image": "node" } }
// 2. write a file (content accepts a UTF-8 string directly)
{ "function_id": "sandbox::fs::write", "payload": {
    "sandbox_id": "<uuid>", "path": "/home/app/main.js",
    "content": "console.log('hi')\n"
} }
// 3. run it (3 valid cmd shapes — pick whichever you like)
{ "function_id": "sandbox::exec", "payload": {
    "sandbox_id": "<uuid>", "cmd": "node", "args": ["/home/app/main.js"]
} }
// 4. tear down
{ "function_id": "sandbox::stop", "payload": { "sandbox_id": "<uuid>" } }
```

### Three accepted `cmd` shapes for `sandbox::exec`

```json
{ "cmd": "node /home/app/main.js" }                 // shell-line, shlex-split
{ "cmd": "node", "args": ["/home/app/main.js"] }   // classic POSIX argv
{ "argv": ["node", "/home/app/main.js"] }          // single argv array
```

Shlex is **not** bash — `cmd: "echo $HOME && pwd"` won't expand variables or chain
commands. Use `sandbox::run` with `lang: "shell"` for bash semantics.

### Two accepted `env` shapes for `sandbox::create`, `sandbox::exec`, `sandbox::run`

```json
{ "env": ["FOO=bar", "PATH=/usr/bin"] }   // wire shape (legacy)
{ "env": { "FOO": "bar", "PATH": "/usr/bin" } }   // agent-natural shape
```

### Error responses carry a self-healing payload

Every error returns JSON encoded inside `error.message` (see SandboxErrorWire docs).
Adapter errors carry the SDK's `handler error: ` prefix, so parse from the first `{`:

```js
const detail = JSON.parse(err.message.slice(err.message.indexOf("{")));
// detail.code, detail.type, detail.message, detail.docs_url, detail.retryable
// detail.fix       — ready-to-send next-call payload, null if not auto-fixable
// detail.fix_note  — when present, how to use fix or why it is null; filesystem
//                    errors other than a missing parent carry neither (the message names the path)
```

If `detail.fix` is non-null, **merge** its fields into your original request and
resubmit with `await fn(mergedRequest)` — keep your original fields and let
`detail.fix` override only what it names; do not call `fn(detail.fix)` on its own.
For example `FsParentNotFound` returns `fix: { "parents": true }`, which you merge
into the original `sandbox::fs::write` / `sandbox::fs::mkdir` request rather than
replacing it. `detail.fix_note` spells out the merge. The error IS the recovery path.

## Binding

The router serves `sandbox::*` and nothing else; the adapter worker boots the VMs. The Compose file
that owns the engine picks the adapter:

```yaml
engine:
  sandbox:
    adapter: sandbox-libkrun   # function prefix = the adapter's manifest name; default
    namespace: my-proj         # optional; default = this project's namespace
```

- A Compose-managed engine without an `engine.sandbox` section is bound to `sandbox-libkrun` in the
  owner's namespace. Compose installs the adapter when a VM container, `engine.sandbox` (unless its
  `namespace` names another one) or `compose::add iii-sandbox` asks for it.
- An engine no Compose file manages (External mode: the file has no `engine:` section) gets no
  binding. Set `sandbox:` in that engine's config, or its callers get `S303`.
- Changing the section needs a Compose restart.
- Adapter settings (`image_allowlist`, `custom_images`, `default_*`, `max_*`, `auto_install`, ...)
  are not engine config. They go under `containers.sandbox-libkrun.config_override` with the same
  keys they had under `engine.workers.iii-sandbox`.
- The router reads `adapter::info` again whenever the adapter registers it anew (a restart or a
  swap), so an adapter that implements another contract major gets `S302` on its first call.
- `sandbox::adapter::info` always names the binding. It waits up to 2 s for the adapter's own info,
  then answers with `info: null`.

Host requirements (hardware virtualization, the embedded guest init) belong to `sandbox-libkrun`.

### Sealed worker start (adapter contract 1.8)

The optional `boundary` on `sandbox::create` remains a developer check for an ephemeral sandbox.
The production worker-start contract accepts **no boundary input**: the caller cannot select a VM,
jail, or security tier. This is a wire contract only. It adds no public `sandbox::*` operation,
production sealing, or CLI switch.

A caller must check `AdapterInfo::supports_worker_seal()` (contract major 1, minor ≥ 8, and an
explicit `worker.seal` capability), then call the adapter's `worker::start-sealed` directly.
Adding fields to ordinary `worker::start` would let an older adapter ignore them and start unsealed.
If the capability or operation is missing, or the sealed start fails, never retry as `worker::start`.

The request carries `auth`, `state_key`, `worker_name`, `source`, `env`, `engine_url`, optional
`build`, and a mandatory `seal`. Validate the request before starting any resources. Install and
verify both restrictions before any untrusted worker code runs; if either cannot be enforced, fail the start.

- `seal.mounts` is the complete mount list. Each entry names `host_path`, `guest_path`, `kind`
  (`file` or `directory`), and `read_only`. Before starting the worker, authorize each source,
  resolve it under the adapter's allowed roots, and pin the resolved object. Check the kind of
  that object and mount it without resolving the path again. Keep the object pinned and enforce
  its access mode for the lifetime of the run. Reject overlapping mounts; never expose a parent
  directory to grant access to one file.
- `seal.network` is the complete list of permitted `{host, port}` destinations. Match an exact DNS
  name or IP address and port; no wildcards, port-only grants, or implicit redirect targets. Trusted
  Compose must include the guest-visible engine destination when needed: `engine_url` routes the
  connection but does not grant it. An empty list grants nothing for that resource.

Ready returns `{run: {vm_id, instance, seal_id}, boundary}`. The caller supplies a fresh `seal_id`
(32 lowercase hex digits) for each start; it correlates the request, not credentials or a grade.
For the ready reply, match `seal_id` to the request. Retain all three run fields to correlate later
pages; never use a timestamp. A restart needs a new receipt. The returned `vm` or
`jail` describes the mechanism the adapter actually used, for diagnostics only.

The evidence is the page of `worker::seal-events`, never a worker self-report. Call it with that
run and `after` (initially `0`, then the last confirmed sequence). Its response is
`{run, events, next, dropped}`; an event contains only `sequence`, `at_ms`, `host`, and `port`, not
credentials, environment, or URL paths. Check run identity and sequence continuity before advancing
to `next`; use sequence, not `at_ms`, for ordering. A missing or different run, a cursor gap, or
`dropped > 0` means the evidence is incomplete: fail closed, even if `events` is empty. After a
confirmed stop (`worker::stop` answers `stopped` or `exited`), the adapter answers one more page of the finished run: its final page. A run that
ended by itself (`worker::status` answers `exited`) has a final page too, with every refusal up to
its end, whatever its exit code; an adapter that cannot prove that it holds them all (the
`sandbox-libkrun` boot owner sends no end record, for example) answers an error instead. A sealed
`worker::stop` does not use `grace_ms`: it revokes, reaps, and drains, in at most about 15 seconds.
For a run that ended, `worker::seal-events` waits up to 30 seconds for the reap before it answers.

`adapter::info` of a sealing adapter states in `seal_limits` (`{files, folders, mixed,
writable_folders}`) which `seal.mounts` one run takes. `files` and `folders` are caps; absent or
`null` means no fixed cap, and the host is the limit. `mixed` says whether file and folder grants go
together. `writable_folders` says whether a folder grant can be writable (absent: `false`). A
current adapter sends `{"files": null, "folders": null, "mixed": true, "writable_folders": true}`.
An adapter that sends no `seal_limits` takes one read-only folder alone, or up to 64 files
(`SealLimits::FIRST_RELEASE`).

An adapter that cannot seal on its host sends no `worker.seal` and may say why in
`seal_unavailable`: a list of plain-text reasons, such as
`"cgroup: no delegated cgroup v2 parent with cpu memory pids"`. It is a diagnostic only; it never
changes whether the adapter seals. Compose adds the reasons to `FX_SEAL_ADAPTER_UNSUPPORTED`: at
most 8, each one cut to 400 characters.

An adapter whose sealed start runs in a jail and not in a VM says why in `seal_vm_unavailable`:
one plain-text reason, the VM's first failed check, such as `"missing KVM device"` or the signed
door's reason for role `vmm`. It is sent with `worker.seal` only, and it is a diagnostic only.
Compose asks for it after a sealed run in a jail becomes ready, shows it as `vm_unavailable` in
`compose::status`, and logs a warning with it on a host that runs VMs.

See the [wire fixture](../../../../crates/iii-sandbox-contract/tests/fixtures/worker_seal.json) for a start, receipt, and catch-up page with a denial and a dropped event.

#### How Compose starts a sealed worker (`fx.sealed`)

- **Guest environment.** `env` holds the container's own variables, without `III_*` names, and the
  values of `SEALED_GUEST_ENV`: `III_COMPOSE_DIR`, `III_CONFIG_NAME`, `III_NAMESPACE`, and
  `III_TOKEN`, the run token. The adapter keeps these four `III_*` names, drops every other one,
  and sets `III_URL`, `III_ENGINE_URL`, and `III_WORKER_NAME` itself.
- **Engine route.** `engine_url` is `ws://127.0.0.1:<sealed port>`, the engine's private sealed
  listener. The adapter rewrites a loopback `engine_url` to `SEALED_ENGINE_GATEWAY`
  (`100.96.0.1`), and `seal.network` grants `{100.96.0.1, <sealed port>}` only. The guest presents
  `III_TOKEN` as its bearer there.
- **Order.** `engine::fx::seal::arm`, then `worker::start-sealed` (auth: the project token), then
  the receipt check and the package identity, then `engine::fx::seal::ready`. Every 2 seconds:
  `worker::seal-events`, relayed unchanged to `engine::fx::seal::events`, and `worker::status`.
  A stop: a catch-up page, `engine::fx::seal::revoke`, `worker::stop`, then the final page with
  `"final": true`, before any new `arm` of the same worker.
- **Ready line.** After `ready`, Compose prints one line with the receipt's `boundary` and the
  seal's digest (`generation`), never a value of the seal: `<worker>: sealed run ready: boundary
  jail, seal sha256:<hex>`. `compose::status` shows the same `boundary` while the run is live.
- **Run identity.** `compose::status` shows the receipt's `run` (`{vm_id, instance, seal_id}`) as
  `sealed_run`: the worker's last run that became ready (after `engine::fx::seal::ready`), while it
  is live and after it ends or fails to register, until another run of the worker becomes ready
  (`ChildRecord::last_sealed_run`). With it, the project token (`sandbox_token` in Compose's
  `state.json`) and the container's `state_key` (hex SHA-256 of the state directory, a NUL, and
  the container key: `iii_compose::sandbox::state_key`), an operator calls `worker::seal-events` by
  hand, such as for the final page after a stop.
- **Budgets.** `worker::start-sealed` gets 45 seconds, so that `ready` arrives before the arm
  deadline (`SEAL_ARM_DEADLINE_MS`, 60 seconds). Every other call gets 10 seconds. A sealed
  `worker::stop` gets the larger of the grace and 15 seconds, plus 10 seconds. The final page gets
  40 seconds: the adapter's reap wait, plus one call.
- **Failures.** A failed start revokes first (`failed`), then stops the boot. When the adapter
  does not confirm the stop of a failed start or of a run, the worker is
  `FX_SEAL_STOP_UNCONFIRMED`, and Compose does not start it again by itself. A page call that does
  not answer in time is sent again at the next poll, from the same cursor. A live page call that
  fails is `FX_SEAL_LOST`; a final page that the engine did not take is
  `FX_SEAL_EVIDENCE_UNDELIVERED`. A run that ends by itself with a code that is not 0, after its
  final page reached the engine with no lost event, is `FX_SEAL_WORKLOAD_EXITED` with that code.
  A run whose `worker::status` has an `end_reason` is that code when Compose knows it, such as
  `FX_SEAL_MEMORY_LIMIT` (the macOS memory watchdog), with the adapter's text; else
  `FX_SEAL_WORKLOAD_EXITED`, with the adapter's code and text after the exit code. With lost
  events (`dropped > 0`), `FX_SEAL_INVALID`. When the engine answers
  a page with `FX_BREACH_NOT_PERSISTED`, it already took the page: the next page starts at that
  page's `next`.

#### Engine evidence path (iii fx)

The engine trusts only what Compose relays with the engine control secret. Compose gets the secret
on a managed engine's private stdin (`III_COMPOSE_ENGINE_LIFELINE_STDIN=2`, first line
`{"fx":{"control","sealed_listener","breaches"}}`); no other engine seals a worker.

```
Compose ── engine::fx::seal::arm {token_hash, fx, generation, package, config_name,
                                 config_references, config_override} ──────────────► Armed (60 s)
guest   ── sealed listener, Authorization: Bearer <run token> ─────────────────────► bound connection
Compose ── adapter worker::start-sealed ─► receipt ─► engine::fx::seal::ready ───────► Live (lease 10 s)
Compose ── worker::seal-events page ─► engine::fx::seal::events {after, page} ───────► lease renewed;
           refusals: breach recorded; dropped > 0: breach, run invalid; gap: run invalid
Compose ── engine::fx::seal::revoke {reason} ──────────────────────────────────────► Revoked or Invalid
Compose ── one engine::fx::seal::events {"final": true} after revoke ────────────────► breach intake only
```

- The four `engine::fx::seal::*` functions check `control_token` before they read anything else. A
  wrong token gets `FX_SEAL_FORBIDDEN` with no detail. Wire types and codes:
  `crates/iii-sandbox-contract/src/seal_control.rs`.
- A seal grants only the engine's sealed listener (`ManagedEngine::seal_control().sealed_listener()`),
  never the main listener. A request there without the run token of an armed or live run gets HTTP
  401 `FX_SEAL_UNBOUND` before the upgrade.
- A bound connection registers under the bound worker name, in the bound namespace, with the armed
  fx installed before its first frame. It reaches the functions that worker connections registered
  in its namespace (not `compose::*` or the sandbox adapter), the SDK functions in `default`
  (`engine::workers::register`, `channels::create`, `functions::list`, `functions::info`,
  `fx::check`, `log::*`, `baggage::*`), `engine::workers::list` (a read: a sealed worker sees each
  connected worker's `WorkerSummary`: id, name, description, version, namespace, runtime, os,
  status, function count, connect time, running invocations, isolation, and IP address),
  `engine::observers::list` for a function of its own run only (see the next item), and its own
  `config_name` entry only: `configuration::get`, `configuration::ensure`, and
  `configuration::set` with that `id`, and an observer of `configuration::on-updated`, each as the
  engine hosts it (`Engine::sealed_calls_own_configuration`,
  `Engine::sealed_observes_own_configuration`). The engine narrows that observer's filters to the
  events of the own entry (`SealBond::own_configuration_filters`), so it never gets the events of
  another entry. A sealed `configuration::ensure` whose `initial_value` holds a `${VAR}` reference
  is refused: `configuration::get` would fill it from the engine's environment. An `ensure` of the
  existing own entry replaces its name, description, schema, and metadata (accepted). Its answer
  holds the active value, as `configuration::get` with `raw: true`
  (`ConfigurationWorker::reads_active_value_only`). The arm's `config_override` is in the
  `SealBond` of the run: it lives and ends with the run, and is in no answer, event, call record
  or log. The engine merges it over the active value in each answer to that run
  (`ConfigurationWorker::sealed_entry`), so a stored value that changes during the run never
  uncovers one that the override hides. A sealed write whose merged value the schema refuses
  changes nothing (`ConfigurationWorker::checked_override`). An unsealed caller gets the entry as
  before. An engine without the field refuses an arm that has it. A sealed
  `configuration::set` whose `value` holds a `${VAR}` reference that is not one of the arm's
  `config_references` (the same string at the same path) is refused with
  `FX_SEAL_CONFIG_REFERENCE`, by path and variable names only, before the store expands the value
  for its schema check (`SealBond::sets_unlisted_reference`); the configuration worker checks the
  id and the references again from the engine-injected `_caller_worker_id`
  (`Engine::sealed_write_refusal`). A `configuration::set` or `configuration::ensure` through a queue (`Enqueue`) is refused:
  its consumer runs it later, with no caller to check. `configuration::register` and
  `configuration::migrate` stay closed. The arm refuses a `config_name` that is the name of an
  engine module or an id an in-process configuration listener applies, or that a live sealed run
  of another worker holds (`FX_SEAL_INVALID`). `engine::fx::check` previews a call with no action,
  so it can allow a `configuration::set`, a `configuration::ensure` or an `engine::observers::list`
  that is refused through a queue.
- A row of `engine::observers::list` tells about other workers: the name, connection id and namespace
  of the observing worker, the agent it declares, the target and its namespace, and the args,
  filters, state, counters and policy of the observer. A bound connection gets the rows of functions that a connection of its own run
  owns now, in two steps. The call is let in only when `function_id` is the exact id of such a
  function, `namespace` is absent, null or the bound one, and the call does not go through a queue
  (`Engine::sealed_calls_about_own_function`); any other call is `FORBIDDEN`. Then the engine
  chooses the rows by the owner of each function when it answers (`Engine::sealed_owns_function`):
  a function that left the run after the first step, or the same id in another namespace, shows no
  row. A run that registers an id that a stopped worker had, or that nobody had, in its namespace
  gets the rows of that id: the engine sends the args, filters, observing worker and agent of these
  observers to each new host of a function anyway. `engine::observers::get` and `engine::observers::dispose` stay closed.
- The first own-entry `ensure` or `set` of a bound connection claims the entry for its
  (namespace, worker) in the store entry `iii-fx-sealed-entries`
  (`workers/configuration/sealed_entries.rs`). The claim is refused while another connected worker
  has the name as its default name (`iii_sandbox_contract::default_config_name`), or another
  (namespace, worker) holds it. A worker whose default name is a claimed entry of another
  (namespace, worker) gets `FORBIDDEN` on each configuration call of it, connected or not when the
  guest wrote it; such a call waits up to 3 s for its caller's worker name, which
  `engine::workers::register` brings. A `migrate` from a claimed entry is refused for every
  caller. The operator removes a claim with a `configuration::set` of that entry.
- A bound connection's `configuration::get` (not `raw`) expands only the references of the
  operator's `config_override`: the arm's `config_references`, each a string at its path
  (`iii_sandbox_contract::ConfigReference`). When the active value holds any other `${VAR}`
  (a seed under Compose's injection that surfaces, or a write after the start), the read is
  refused with `FORBIDDEN`, by path and variable names only (`Engine::sealed_reference_refusal`,
  from the engine-injected `_caller_worker_id`). Absent: no reference expands. The
  `configuration::on-updated` event holds no value. Compose refuses the same references at the
  start (`FX_SEAL_CONFIG_REFERENCE`), and a sealed container whose configuration name another
  container shares (`FX_SEAL_CONFIG_SHARED`).
- Every other function is refused with `FORBIDDEN`, and the message names the fx seal. The engine
  logs each refusal at warn (worker, connection, function id and namespace cut to 256 bytes),
  once per connection, namespace, and function each minute, for at most 32 such keys per run
  whatever its connections, then one line for the rest; a full table evicts the run that
  logged last the longest ago (`fx/seal/denials.rs`).
- Live evidence is in memory only. A lost control connection or a lease without a page suspends
  it; a continuous page makes it live again, and the connection that sends that page is the control
  connection from then on. An engine restart ends it: the Compose daemon ends with its engine.
- A page starts at or before the engine's cursor. A page sent again after a lost answer repeats
  events the engine took: the engine takes only the part after its cursor, so no refusal is
  recorded twice. A page that starts after the cursor is a gap: the run is invalid.
- A sealed connection cannot register an HTTP function (the engine would call it from the host)
  or an id of the operator plane (`compose::*`, `sandbox::*`, `<adapter>::adapter::*`,
  `<adapter>::worker::*`). The four control calls are never observed or recorded by
  `iii-calls-record`.
- Breaches persist in `fx-breaches.v1.json` (mode 0600) in the project state folder. See
  `engine::fx::breaches`, `engine::fx::clear-breach` and `engine::on-fx-breach` in the engine
  protocol reference.

## Functions

All 16 functions are called with `iii.call({ function_id, payload, timeoutMs })`. Recommended `timeoutMs` is in each table; lifecycle ops have meaningful timeout pressure, filesystem ops generally don't (the daemon is local).

### Lifecycle (4)

#### `sandbox::create`

Boot a microVM and return a `sandbox_id`. Recommended `timeoutMs`: `300_000` (cold pull can take 5-30 s).

| Field | Type | Default | Description |
|---|---|---|---|
| `image` | string | required | Preset (`python`, `node`) or `custom_images` key. |
| `cpus` | number | `default_cpus` | vCPUs. Capped by `per_image_caps`. |
| `memory_mb` | number | `default_memory_mb` | RAM ceiling. Capped by `per_image_caps`. |
| `name` | string | none | Human label for `sandbox::list`. |
| `network` | boolean | `false` | Enable guest networking. Relayed network payload then counts as liveness for the idle reaper — a sandbox serving traffic is not "idle". |
| `idle_timeout_secs` | number | `default_idle_timeout_secs` | Override the per-sandbox idle reaper. |
| `env` | string[] | `[]` | `K=V` entries injected into the guest. |
| `boundary` | string | the adapter's default | `vm` or `jail`: one of the `boundaries` that `adapter::info` lists, the default first. One the adapter does not make on this host returns `S305`. Contract 1.7; an older adapter ignores it and makes a VM. |

Returns: `{ sandbox_id, image, boundary }`. An adapter before contract 1.7 sends no `boundary`: a VM.

#### `sandbox::exec`

Run a command inside a live sandbox. Recommended `timeoutMs`: `35_000` (daemon's 30 s default + 5 s margin).

| Field | Type | Default | Description |
|---|---|---|---|
| `sandbox_id` | string (UUID) | required | From `sandbox::create`. |
| `cmd` | string | required | Executable name. |
| `args` | string[] | `[]` | argv tail. |
| `stdin` | string (base64) | none | Bytes piped to the process's stdin. |
| `env` | string[] | `[]` | `K=V` entries merged on top of the boot env. |
| `timeout_ms` | number | `300_000` | Per-exec deadline enforced inside the daemon. Sized for cold `npm install` / `pip install` / `cargo build`; pass a smaller value for probes and version checks. |
| `workdir` | string | guest home | Working directory. |

Returns: `{ stdout, stderr, exit_code, timed_out, duration_ms, success, stdout_truncated, stderr_truncated }`. A `*_truncated` flag is `true` when the adapter cut that stream at its output cap; a contract 1.0 adapter sends neither key.

#### `sandbox::list`

Enumerate active sandboxes. Empty payload (`{}`). Returns `{ sandboxes: [{ sandbox_id, name, image, age_secs, exec_in_progress, exec_in_flight, exec_slots_free, stopped, boundary }] }`; `boundary` is absent from an adapter before contract 1.7. Use `exec_slots_free` for admission, not `exec_in_progress`.

#### `sandbox::stop`

Tear down a sandbox and reclaim resources.

| Field | Type | Default | Description |
|---|---|---|---|
| `sandbox_id` | string (UUID) | required | Sandbox to stop. |
| `wait` | boolean | `false` | Block until the VM process has exited. |

Returns: `{ sandbox_id, stopped }`.

### One-shot (1)

#### `sandbox::run`

Boot a VM, run a code snippet, capture output, and auto-stop — in a single call. The fast path for agents; see the [Agent Quickstart](#one-call-workflow-recommended-sandboxrun) above for the full walkthrough. Recommended `timeoutMs`: `300_000`.

| Field | Type | Default | Description |
|---|---|---|---|
| `image` | string | required | Preset (`python`, `node`) or `custom_images` key. |
| `code` | string | required | Source written to `/tmp/run.{ext}` and executed. |
| `lang` | string | required | `node`, `python`, `shell`, or a literal interpreter binary path. No default. |
| `files` | object[] | `[]` | Extra files dropped in first, each `{ path, content }` (UTF-8). |
| `env` | string[] \| map | `[]` | Injected into the interpreter (both env shapes accepted). |
| `stdin` | string (base64) | none | Bytes piped to the interpreter's stdin. |
| `timeout_ms` | number | `300_000` | Per-run deadline. |
| `keep_sandbox` | boolean | `false` | Keep the VM alive after the run and return its `sandbox_id`. |

Returns: `{ stdout, stderr, exit_code, timed_out, duration_ms, success, stdout_truncated, stderr_truncated, sandbox_id? }`. The `*_truncated` flags are as for `sandbox::exec`. `sandbox_id` is present only when `keep_sandbox: true`; otherwise the VM is stopped on success and on failure.

### Catalog (1)

#### `sandbox::catalog::list`

List the images this engine can boot — bundled presets plus operator-registered `custom_images`. Call it before `sandbox::create` / `sandbox::run` when you don't already know what's available (closes the `S100` "image not in catalog" loop). Empty payload (`{}`).

Returns: `{ images: [ { name, oci_ref, kind } ] }` where `name` is the value you pass to `image`, `oci_ref` is the pulled reference, and `kind` is `"preset"` or `"custom"`. Presets come first; custom entries follow, sorted by name.

### Filesystem (10)

All filesystem functions take `sandbox_id` (UUID) plus operation-specific fields. Bumping the sandbox's idle clock is automatic — fs activity counts as liveness. Errors return `S2xx`.

#### `sandbox::fs::ls`

| Field | Type | Description |
|---|---|---|
| `sandbox_id` | string | Sandbox to operate in. |
| `path` | string | Directory to list. |

Returns: `{ entries: FsEntry[] }` where each entry has `{ name, is_dir, size, mode, mtime, is_symlink }`.

#### `sandbox::fs::stat`

| Field | Type | Description |
|---|---|---|
| `sandbox_id` | string | Sandbox to operate in. |
| `path` | string | Path to inspect. |

Returns: `{ name, is_dir, size, mode, mtime, is_symlink }`.

#### `sandbox::fs::mkdir`

| Field | Type | Default | Description |
|---|---|---|---|
| `sandbox_id` | string | required | Sandbox to operate in. |
| `path` | string | required | Directory to create. |
| `mode` | string | `"0755"` | Octal permissions. |
| `parents` | boolean | `false` | Create intermediate directories (`mkdir -p`). |

Returns: `{ created: boolean }`.

#### `sandbox::fs::write`

Write a file into the sandbox. The body is given by exactly one of `content` or `content_b64`:

- `content: "<utf-8 string>"` — a bare JSON string written verbatim. The agent-natural form for source/text.
- `content_b64: "<base64>"` — inline binary (decoded before write).
- `content: <StreamChannelRef>` — an object channel handle for large/streaming uploads from a programmatic caller (channel-paced, no envelope timeout cap).

| Field | Type | Default | Description |
|---|---|---|---|
| `sandbox_id` | string | required | Sandbox to operate in. |
| `path` | string | required | Destination path inside the guest. |
| `mode` | string | `"0644"` | Octal permissions for the new file. |
| `parents` | boolean | `false` | Create missing parent directories. |
| `content` | string \| StreamChannelRef | one of `content`/`content_b64` | UTF-8 string (inline) or a channel handle (streaming). |
| `content_b64` | string | one of `content`/`content_b64` | Base64-encoded inline binary body. |

Returns: `{ bytes_written, path }`.

#### `sandbox::fs::read`

Read a file out of the sandbox. Always returns a `content: StreamChannelRef` the caller can subscribe to for the full file bytes. For UTF-8 text files under 1 MiB, the response also includes an inline `body: string` so callers can short-circuit the channel subscription and use the body directly.

| Field | Type | Description |
|---|---|---|
| `sandbox_id` | string | Sandbox to operate in. |
| `path` | string | Path to read. |

Returns: `{ content: StreamChannelRef, body?: string, size, mode, mtime }`.

- `content` is always populated. The same bytes are delivered through it whether or not `body` is also set, so peers that statically type `content` as `StreamChannelRef` keep working unchanged.
- `body` is present (`Some`) for files that fit in the 1 MiB inline cap **and** decode cleanly as UTF-8. Absent (`None`) for large or binary files — read those through `content` instead.

#### `sandbox::fs::rm`

| Field | Type | Default | Description |
|---|---|---|---|
| `sandbox_id` | string | required | Sandbox to operate in. |
| `path` | string | required | Path to remove. |
| `recursive` | boolean | `false` | Recurse into directories (`rm -r`). |

Returns: `{ removed: boolean }`.

#### `sandbox::fs::chmod`

| Field | Type | Default | Description |
|---|---|---|---|
| `sandbox_id` | string | required | Sandbox to operate in. |
| `path` | string | required | Target path. |
| `mode` | string | required | Octal permissions (e.g. `"0644"`). |
| `uid` | number | unchanged | New owner UID. |
| `gid` | number | unchanged | New group GID. |
| `recursive` | boolean | `false` | Apply recursively to a directory tree. |

Returns: `{ updated: number }` — count of paths changed.

#### `sandbox::fs::mv`

| Field | Type | Default | Description |
|---|---|---|---|
| `sandbox_id` | string | required | Sandbox to operate in. |
| `src` | string | required | Source path. |
| `dst` | string | required | Destination path. |
| `overwrite` | boolean | `false` | Allow overwriting an existing destination. |

Returns: `{ moved: boolean }`.

#### `sandbox::fs::grep`

Recursive regex search.

| Field | Type | Default | Description |
|---|---|---|---|
| `sandbox_id` | string | required | Sandbox to operate in. |
| `path` | string | required | Root path. |
| `pattern` | string | required | Regex (Rust `regex` crate syntax). |
| `recursive` | boolean | `true` | Walk subdirectories. |
| `ignore_case` | boolean | `false` | Case-insensitive match. |
| `include_glob` | string[] | `[]` | Gitignore-style include filter. |
| `exclude_glob` | string[] | `[]` | Gitignore-style exclude filter. |
| `max_matches` | number | `10000` | Stop after N matches. |
| `max_line_bytes` | number | `4096` | Truncate any single line longer than this. |

Returns: `{ matches: FsMatch[], truncated }` where each match has `{ path, line, content }` and `line` is 1-based.

#### `sandbox::fs::sed`

Find-and-replace across files. Pass either `files` (explicit list) or `path` (walk like grep) — exactly one. Passing both, or neither, returns `S210`.

| Field | Type | Default | Description |
|---|---|---|---|
| `sandbox_id` | string | required | Sandbox to operate in. |
| `files` | string[] | `[]` | Explicit list of paths. Mutually exclusive with `path`. |
| `path` | string | none | Root path to walk. Mutually exclusive with `files`. |
| `recursive` | boolean | `true` | Walk subdirectories. Only meaningful with `path`. |
| `include_glob` | string[] | `[]` | Include filter (only with `path`). |
| `exclude_glob` | string[] | `[]` | Exclude filter (only with `path`). |
| `pattern` | string | required | Regex or literal (see `regex` flag). |
| `replacement` | string | required | Replacement string. |
| `regex` | boolean | `true` | Treat `pattern` as a regex; `false` for literal. |
| `first_only` | boolean | `false` | Replace only the first match in each file. |
| `ignore_case` | boolean | `false` | Case-insensitive match. |

Returns: `{ results: FsSedFileResult[], total_replacements }`.

## Example: create → exec → stop

```typescript
import { registerWorker } from 'iii-sdk'

const iii = registerWorker('ws://127.0.0.1:49134')

const { sandbox_id } = await iii.call({
  function_id: 'sandbox::create',
  payload: { image: 'python', cpus: 1, memory_mb: 512 },
  timeoutMs: 300_000,
})

const out = await iii.call({
  function_id: 'sandbox::exec',
  payload: { sandbox_id, cmd: 'python3', args: ['-c', 'print(2 + 2)'] },
  timeoutMs: 35_000,
})
console.log(out.stdout) // "4\n"

await iii.call({
  function_id: 'sandbox::stop',
  payload: { sandbox_id, wait: true },
})
```

```python
from iii import register_worker

iii = register_worker("ws://127.0.0.1:49134")

result = await iii.call_async({
    "function_id": "sandbox::create",
    "payload": {"image": "python", "cpus": 1, "memory_mb": 512},
    "timeout_ms": 300_000,
})
sandbox_id = result["sandbox_id"]

out = await iii.call_async({
    "function_id": "sandbox::exec",
    "payload": {"sandbox_id": sandbox_id, "cmd": "python3", "args": ["-c", "print(2 + 2)"]},
    "timeout_ms": 35_000,
})
print(out["stdout"])  # "4\n"

await iii.call_async({
    "function_id": "sandbox::stop",
    "payload": {"sandbox_id": sandbox_id, "wait": True},
})
```

## Errors

Adapter errors reach the caller untouched, as the typed `SandboxError` wire payload
(`{type, code, message, docs_url, fix, fix_note, retryable}`) behind the SDK's `handler error: `
prefix. Every code, its meaning and its fix is documented at
https://iii.dev/docs/creating-workers/sandboxes. The router adds four:

- `S301`: the bound adapter is not connected (retryable). The message names the fix: in the namespace's
  Compose project, `compose::up container=<key>` starts an adapter it declares but is not running (after
  `compose::down`, say; `<key>` is the key of the container that runs the adapter, which need not be its
  name), and `compose::add worker=iii-sandbox` installs one it does not declare; if none runs, a container
  with `worker: package://<adapter>` in a `worker-compose.yaml` for that namespace.
- `S302`: the adapter speaks another contract major than the router.
- `S303`: no adapter is configured; the engine is not managed by a Compose file and has no `sandbox:` binding.
- `S304`: the connected adapter does not register the called op (not retryable). The router
  answers it only after a 250 ms grace, so an adapter that is still (re)registering its ids is not
  reported as missing them; a replay slower than that still gets `S304`. A `function_not_found`
  that a registered op returns is the adapter's own error and passes through unchanged.
