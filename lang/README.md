# iii, the language

A compiled language for workers of the iii mesh. Its compiler knows the types, errors and effects of every worker, so a call to another worker reads like a local one and is checked like one. A program is a native worker that speaks the iii protocol over `ws`.

```rust
import { count } from stock

/// How many of a product are left.
export fn look(sku: String): { sku: String, left: Int } {
  return { sku, left: count(sku) }
}
```

## Try it

    cargo build --release            # needs Rust and clang; with tcc on the path, `dev` and `test` build in milliseconds
    target/release/iiic new hello
    target/release/iiic test hello
    target/release/iiic learn        # how iii is written

`iiic` without an argument lists its commands. The same compiler is the worker `lang`, in the workers repository, for the ADE, agents and other workers.

## What is here

- `src/`, `rt/`: the compiler, and the runtime that is in every program
- `examples/`: workers that ran on the engine. Build `pricing` and `stock` first, then `orders` and `dashboard`, then the rest. Three tests of `laws` and one each of `refill` and `mixed` fail on purpose, to show what the tests find. `mixed` calls a worker in Python (`pystock`, with the iii SDK) and one in Kova (`kquote`, built from `bench/same-worker/quote.kova`)
- `bench/`: nine programs against Kova, Blood and C: `IIIC=.. KOVA=.. BLOOD=.. python3 run.py`, with `results.txt`
- `scripts/toolchain.sh`: what an install needs on a machine without a C compiler, in one folder

## Tests

    cargo test --release
    python3 tests/refused.py examples                             # programs that must not compile, each with its message
    python3 tests/hostile.py <program> <interface.json> 20 1      # an engine that sends broken messages

## Limits

- No program for macOS has run on a Mac yet.
- Blood is about 9% faster in the ray tracer, and Kova makes a small release build faster.
- Sorting and maps use more memory than in Kova and Blood.
- There are no macros.
