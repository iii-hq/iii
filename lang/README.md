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

    pip download --no-deps ziglang==0.17.1 && unzip -q ziglang-*.whl -d zig && chmod +x zig/ziglang/zig
    scripts/toolchain.sh zig/ziglang toolchain
    III_ZIG=zig/ziglang/zig python3 scripts/llvm.py linux-x64 llvm      # or linux-arm64, macos-arm64, macos-x64
    III_TOOLCHAIN=$PWD/toolchain III_LLVM=$PWD/llvm cargo build --release
    target/release/iiic new hello
    target/release/iiic test hello
    target/release/iiic learn        # how iii is written

The result is one file that needs no C compiler and no linker, and makes programs for all four machines. Without the two variables, `cargo build` gives an `iiic` that checks programs and makes none.

`iiic` without an argument lists its commands. The same compiler is the worker `lang`, in the workers repository, for the ADE, agents and other workers.

## What is here

- `src/`, `rt/`: the compiler, and the runtime that is in every program. `src/low/` goes from the checked program to the processor: by LLVM for release, by Cranelift for `dev` and `test`
- `examples/`: workers that ran on the engine. Build `pricing` and `stock` first, then `orders` and `dashboard`, then the rest. Three tests of `laws` and one each of `refill` and `mixed` fail on purpose, to show what the tests find. `mixed` calls a worker in Python (`pystock`, with the iii SDK) and one in Kova (`kquote`, built from `bench/same-worker/quote.kova`)
- `EDITIONS.md`, `editions/`: what stays as it is from now on, and the workers that show it
- `bench/`: nine programs against Kova, Blood and C: `IIIC=.. KOVA=.. BLOOD=.. python3 run.py`, with `results.txt`
- `scripts/`: what makes `iiic` itself. `llvm.py` takes LLVM and its linker from conda-forge, by hash, as one library; `toolchain.sh` is what compiles the runtime. Users get none of it

## Tests

    cargo test --release
    III_RELEASE=1 iiic test <worker>                              # the tests of a worker, on a release build
    python3 tests/refused.py examples                             # programs that must not compile, each with its message
    python3 tests/same.py 30 1                                    # random programs, with the answers of the same in Python, on the dev and the release build
    python3 tests/editions.py                                     # what was written for an edition goes on as it was: EDITIONS.md
    python3 tests/with.py                                         # what `with` says of a call is in its message, on every kind of build
    III=<engine> python3 tests/mesh.py                            # two workers on a real engine: types, errors and streams between them
    python3 tests/busy.py                                         # long calls do not hold up short ones, and say the same as alone
    python3 tests/hostile.py <program> <interface.json> 20 1      # an engine that sends broken messages

## Limits

- No program for macOS has run on a Mac yet.
- In programs that only compute with numbers, iii, Kova, Blood and C are equally fast. Kova makes a small release build faster.
- The first release build of a large worker is slow: 27 seconds for 18,000 lines on 4 cores. After that only what changed is made again.
- Sorting and maps use more memory than in Kova and Blood.
- A call that has looked at what the worker keeps, and then computes for long without a wait, holds up the other calls of that worker until it is done, or for 10 seconds.
- There are no macros.
