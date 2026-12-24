---
title: iii fx — functions that are proven
tagline: "A function comes with a proof about its own code. It is live at once, two checkers read the proof in the background, and its grade rises to proven."
date: 2026-12-23
tags: [fx, proofs, lean, engine]
status: draft
---

# iii fx: the grade `proven`

Status of the work that starts from `feat/effects` at iii `08309bca` and workers `aeff56c`.

## The goal

Every function in iii can prove what it does, and the whole system runs on those proofs. The proof comes
with the function. The function is always accepted, and only its grade differs. A proof means the same to
iii whatever language it was written for.

## Decisions

1. **The engine owns the statement and the world.** A proof is about `Iii.Proven handler effects laws`,
   whose library the engine knows by fingerprint. A worker brings its code and the proof, and nothing
   that says what they mean.
2. **The proof is about the code that runs, and not about a model of it.** The Rust of the function is
   translated by the build. `State.code_is` says that the translated Rust asks for the same things in the
   same order as the function that the theorems are about, whatever it is answered.
3. **A function decides, and its worker provides.** The decision is plain Rust that takes what it needs
   as a trait. So what is proved is small, and what is trusted has a place where it can be read.
4. **Two checkers of others decide**, in processes of their own, after the function is live. The engine
   reads the claim itself, and gives the checkers what it read, written again: a file can not say one
   thing here and another one there.
5. **The grade needs the binary.** Only a build can say that a program in Lean and a binary have one
   source. `fx::prove` and `iii build` keep a record by the digest of the binary, and Compose vouches for
   a sealed run of exactly that binary.
6. **A proof stands in for coverage, and not for the seal.**
7. **`idempotent` is three laws**: `retry`, `same-reply` and `silent`. `state::compare-and-set` has the
   first, and there are proofs that it does not have the others.
8. **The engine retries only what reads.** The law `retry` is about tries with nobody else between them,
   which only the caller can know.
9. **The store has a proof too, and what is assumed is shown.** `Iii.Proven` is about a store that does
   what it is asked. `Iii.Stands` says that the code of a store does. A worker says which store it uses,
   Compose vouches for its program as for that of the function, and `assumes` of
   `engine::functions::info` names what is left. It does not change the grade: a function on Redis is as
   proven as it was.

## What there is

| What | Where |
|---|---|
| A function, a world, effects, laws, and many runs at once, in Lean, with no Mathlib | `proofs/lean` |
| What a proof claims, and of which program, from its file alone | `crates/iii-fx-proof` |
| The check in the background, what the checkers said, the grade | `engine/src/fx/seal/proof.rs`, `engine/src/engine/tests/fx_graph/proven.rs` |
| `fx::prove`, and the same in `iii build` | `crates/iii-compose/src/fx/prove.rs` |
| `RegisterFunction::proof` of the Rust SDK | `sdk/packages/rust/iii/src/proof.rs` |
| Twelve of the functions of `state`, proven | workers: `state/src/decide.rs`, `state/proofs` |
| The store of `state`, in memory and on disk, its barrier and its update operations, proven | workers: `state/src/decide/`, `state/proofs` |
| All of it live, with a caller that takes only `proven` and with a broken build | `examples/proven-state` |
| The rules of the grades and the tiers, in Coq | `proofs/coq` |

## What it costs

Measured on two processors, release builds, State with twelve proven functions and their store (18 MB of
proof, 2.9 MB sent).

| What | Time |
|---|---|
| A call of a proven function | The same as of today's `state`: each median is within 3%, and one binary differs by more than that from run to run. |
| From the start of the worker until it is live | 25 ms, with a proof or without. |
| Until it is proven, when the engine knows the proof | 50 ms |
| The first check of a new proof, in the background | 1.7 s for all of State, or 3.6 s while a caller keeps both processors busy. Calls go on: half of them take about 0.2 ms, and in 20 runs none took more than 20 ms. |
| The upload of a new proof over a slow link (20 Mbit/s) | 2 s. A call that comes meanwhile waits for one piece, 55 ms. In one message it waited 1.5 s. |
| The same for a proof of one function | 0.35 to 0.46 s in the slower checker. |

## Open

| What | Why | What closes it |
|---|---|---|
| Workers from the registry. | Nobody there builds the proof with the binary. | A build at the registry that runs `fx::prove`, and a signature of the record that Compose checks. |
| The checkers, Aeneas and Lean must be installed by hand. | They are not in a release of iii. | The two checkers beside `iii` (5 MB). The other two as a download of `fx::prove`. |
| `async` is taken out before the translation. | Aeneas has no `async`. | Nothing better now: the step is small, and refuses what it does not know. |
| A store that is stopped in the middle. | State saves every 5 s. What it had not saved is lost, a claim that was won too. | `durable` for the claim, or a log that is written first. |
| Redis under State. | Its steps are Lua. A test compares it with the proven store on random steps. | The same script for both, or a proof about Lua. |
| `Entry.lean` is written by hand. | It says what the worker does when the Rust asks. | Needs of the SDK (a store, a call) with one entry for all workers. |
| TypeScript, Go, Python. | Each needs its own translation to the same library. | LemmaScript, Goose with Perennial, Strata. A conformance suite for all of them. |
| Laws between functions, such as "one winner". | The engine reads effects and three laws. | Name a theorem by its fingerprint, so that a caller can ask for it. |
