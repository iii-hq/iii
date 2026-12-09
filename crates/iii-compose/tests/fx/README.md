# Replay fixtures of `fx::check`

Recorded runs of the boundary test of the demo (`validate.py check <worker>`).
`tests/fx_replay.rs` gives each run to the `Replay` driver and checks that
`fx::check` writes the same `effects.json` and `interface.json`, byte for byte.

## Files

One folder per worker:

| File | What it has |
|------|-------------|
| `observed.json` | What the driver gives back: the cases, the start of the target, the engine catalog, each run of a case (flows, files, mock requests, calls, coverage snapshot), the refusal, the client problems. Also what compose and `cases.json` give to the target. |
| `scan.json` | The scan of the target, before the places are resolved. None for `http` (no source). |
| `project.json` | The other `path://` workers of the run (what compose gives to each, and its scan), and the `interface.json` of each dependency of the target. |
| `check.json` | Each type of the target with its place resolved, and the errors and warnings of the list. |
| `effects.json` | The list that the demo wrote. |
| `interface.json` | The interface that the demo wrote. |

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

## How to make them again

`validate-dump.patch` makes `validate_fxdump.py` from `validate.py` of the
demo. It changes no step of the check. It records what the check saw, and
writes the files above to `FX_DUMP` in place of the worker folder.
`FX_COMPOSE` names another compose file (for `state`).

```text
cd demo-boundary
patch -o validate_fxdump.py validate.py < validate-dump.patch
FX_DUMP=/some/folder/orders python3 -I validate_fxdump.py check orders
```

Run one check at a time: the demo uses fixed ports.
