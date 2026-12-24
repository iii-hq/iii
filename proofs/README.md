# Proofs

What iii fx says of a grade, as theorems.

| Folder | What it is |
|---|---|
| `lean` | What `proven` means: a Function, the world that it asks, its effects and its laws. Every proof that a worker sends is about these definitions, and the engine knows them by their fingerprint. |
| `coq` | The rules of the engine itself: what earns a grade, and what a tier admits. |

## `lean`

```console
cd proofs/lean && lake build
```

It needs Lean 4.36 and nothing else, no Mathlib. Read it in this order:

| File | |
|---|---|
| `Iii/Function.lean` | A Function decides, and asks for everything else. `Code.Is` ties the code of a language to it. |
| `Iii/Store.lean` | All that can be asked, and all that can happen then: a store that is away, one that did the work and lost the answer. |
| `Iii/Effects.lean` | `Within`: what it can touch, on every path. `Within.sound`: that holds for every real execution, wherever it stops. |
| `Iii/Laws.lean` | `retry`, `sameReply`, `silent`: the three questions in the word idempotent. |
| `Iii/System.lean` | Many runs at once: any schedule, any crash. |
| `Iii/Proven.lean` | `Proven handler effects laws`, the statement that the engine writes itself. |
| `Iii/Kept.lean` | `Stands handler keeper`: the store under a handler is proven too, and what follows from both. |
| `examples/Stock.lean` | Three small handlers with their proofs, and the proof that one of them is not safe to try again. The tests of iii use it. |

A change of what `Iii.Proven` or `Iii.Stands` means changes its fingerprint. Put the new one in `LIBRARY`
or `STORE` of `crates/iii-fx-proof/src/claim.rs`; every worker then proves again. `lean/check.sh` compares
them, and makes the proof that the tests read again.

A real worker is in `iii-hq/workers`: `state/proofs`.

## `coq`

```console
proofs/coq/check.sh           # check everything
proofs/coq/check.sh --write   # and write the cases that the Rust tests replay
```

Checked by Coq 8.18, with no axioms.

| File | What it is about | What ties it to the Rust code |
|---|---|---|
| `Grade.v` | `run_grade`: what earns `enforced` and `proven`, and the grade of a chain | `grade-table.csv` has every input. A test compares each one. |
| `Policy.v` | The whole decision of `evaluate` | `policy-cases.txt`: 3,000 random paths and calls, half allowed |
| `Sound.v` | The end-to-end claim: no execution of an allowed call has an effect that some scope did not grant | It rests on the others |

The theorems worth reading first:

- `Sound.no_ungranted_effect`. Cycles of functions are no problem: the induction is on the run, so no
  function is assumed safe because another one is.
- `Policy.a_higher_grade_never_loses`: no policy must be rewritten for the grade `proven`.
- `Grade.no_self_award` and `Grade.withdraw_leaves_enforced`.

`check.sh` also breaks four definitions, one at a time, and fails when a broken one still checks.

What they do not cover: the lock and the order of events in the engine, and the sandbox. Those are
tested, and trusted.
