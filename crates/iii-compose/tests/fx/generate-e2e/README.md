# The end to end of `fx::generate`

Two JavaScript workers of one project call `state` through the one library that
`fx::generate` writes in `worker-clients/javascript/`. The test is
`engine/tests/fx_generate_e2e.rs`: it needs the `iii` binary of the build.

## Files

| File | What it has |
|------|-------------|
| `project/worker-compose.yaml` | `state` and the two callers on the host. |
| `project/worker-compose.vm.yaml` | The same callers in VMs, on a local `sandbox-libkrun`; `state` stays on the host. |
| `project/workers/orders-a/` | TypeScript. `orders-a::run` writes with `state.set(..)`. `wrong.ts` has a field that `state::set` does not have; `tsconfig.wrong.json` compiles it. `cases.json` is for `fx::check`. |
| `project/workers/orders-b/` | JavaScript. `orders-b::run` reads with `withClient(iii).state.get(..)`. |

Both compose files name `state` as `path://${STATE_DIR}`. The test sets
`STATE_DIR` to a copy of the `state` folder of iii-hq/workers, with its build at
`$STATE_DIR/state`. Each worker gets `iii-sdk` from `vendor/iii-sdk.tgz`: the
Node SDK of this tree, packed by the test. The packed SDK names
`@iii-dev/helpers` at the version of this tree, and pnpm gets it from the
registry.

The two compose files share the project folder. By default, Compose keeps the
state of both in `.iii/compose/default`, and refuses the second file. The test
sets `III_COMPOSE_STATE_DIR`, so Compose keeps the state of each file apart.

## The steps

| Step | What the test does | What must be true |
|------|--------------------|-------------------|
| 1 | Copies the project, copies and builds `state`, packs the Node SDK, starts an engine and a bare compose daemon in the project folder, with a new HOME and a free port. | |
| 2 | `iii call fx::generate target=javascript worker=state`, two times. | The first call writes the 6 files, with no warning, and gives the install line `npm install ../../worker-clients/javascript` for each caller. The second call writes nothing, and the files keep their bytes. |
| 3 | `pnpm add --ignore-workspace ../../worker-clients/javascript` in each caller, then `tsc` in `orders-a`. | `package.json` has `"worker-clients": "link:../../worker-clients/javascript"`. `tsc -p tsconfig.json` passes. `tsc -p tsconfig.wrong.json` fails on `valeu` in `StateSetInput`. |
| 4 | `compose::up` of `worker-compose.yaml`; `orders-a::run` then `orders-b::run`. | `orders-b` reads the value that `orders-a` wrote. |
| 5 | `compose::up` of `worker-compose.vm.yaml`; the same calls with another order. | Each caller runs in a VM (`iii call sandbox::start`). `orders-b` reads what `orders-a` wrote, and the value of step 4. |
| 6 | `iii call fx::check path=./workers/orders-a`. | No error. The call `state::set` of `orders-a::run` has its place in `worker.ts`: the scan read `state.set(..)`. `interface.json` has items `from` `state::set`. |

`the_library_serves_two_workers_on_the_host` runs steps 1 to 4. It says SKIP
and passes when `III_FX_E2E_WORKERS` is not set, or `node`, `pnpm` or `cargo`
is not in PATH. With `III_FX_E2E_REQUIRED=1`, it fails there instead: the job
`fx-generate-e2e-linux` of `.github/workflows/ci.yml` sets it.
`the_library_serves_two_workers_in_vms` runs steps 1 to 6, and is ignored: it
boots microVMs.

## How to run

The host steps need the network (pnpm) and `pnpm install` at the root of this
repository.

```sh
III_FX_E2E_WORKERS=<a checkout of iii-hq/workers at feat/effects> \
  cargo test -p iii --test fx_generate_e2e -- --nocapture
```

The VM steps also need KVM (or HVF) and a build of `sandbox-libkrun` that
mounts `/worker-clients` (sandbox contract 1.6, `worker.mounts`):

```sh
III_FX_E2E_WORKERS=<workers> III_E2E_SANDBOX_LIBKRUN=<sandbox-libkrun binary> \
  cargo test -p iii --test fx_generate_e2e -- --ignored --nocapture
```

`III_FX_SANDBOX_HOME` is the HOME of the adapter of `fx::check`, as for the
check. `III_FX_E2E_KEEP=1` keeps the folder of the run.

The run folder is in `CARGO_TARGET_TMPDIR`. The build of `state` uses one cache,
`CARGO_TARGET_TMPDIR/fx-generate-e2e-cargo`, for each run. In a VM, each caller
installs with `corepack pnpm install --prod` (the `node` image has no pnpm).
