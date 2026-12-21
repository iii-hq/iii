# iii-fx-core (spike)

A verified model of `iii-fx-policy`: the grades and the allow/deny decision of
`evaluate(path, call)`, with [Verus](https://github.com/verus-lang/verus) proofs.

Nothing in the engine or in a worker uses this crate. The engine still calls
`iii-fx-policy`; this crate runs only in tests and in CI.

## What is proven, and on what

The proofs are about the model. Its rule, `scope_allows`, restates the checks of
`check_scope` one to one (unknown functions, effects, io, connections, unnamed
connections, chain floor, proof of absence). So "exec equals spec" mostly shows
that the loops are right. The one real abstraction is that testing the
cheapest covering tier equals asking whether some covering tier passes. The
trust base is the rule text plus the tests below.

| Law | Proof |
|---|---|
| `run_grade` gives `enforced` only for a sealed, confirmed, uncapped function | `grade::run_grade` (ensures) |
| Below `enforced`, `run_grade` never passes the entry or the ceiling | `grade::run_grade` (ensures) |
| The chain grade is the lowest link, and `unknown` with no link | `grade::chain_grade` (ensures) |
| `unknown` meets no requirement; `proven` is never met | `lemma_unknown_meets_nothing`, `lemma_proven_is_never_met` |
| Testing the cheapest covering tier equals testing for some covering tier | `policy::item_passes` (ensures) |
| `check_scope` and `evaluate` equal the rule (`scope_allows`, `path_allows`) | `policy::check_scope`, `policy::evaluate` (ensures) |
| `delete` covers `write` covers `read` | `lemma_higher_level_covers_lower` |
| For a given path, a scope more never widens the decision | `lemma_path_is_an_intersection` |
| Inside a scope, a tier more never refuses | `lemma_more_tiers_never_refuse` |
| A higher chain grade never refuses | `lemma_higher_chain_grade_never_refuses` |
| An admitted unknown function authorizes no effect, io or connection | `lemma_unknown_admits_no_effect` |
| A scope of `proven` tiers allows only an open, explicitly admitted unknown target | `lemma_proven_scope_allows_only_an_open_unknown_target` |

Not modeled: which denial the real crate reports, how `graph.rs` builds the path
(omitted scopes, entry and guard, `joined`), and `CallSummary::joined`.

## How the model is tied to the real code

`tests/model_vs_policy.rs` checks that the model and `iii-fx-policy` decide the same:

- `run_grade` and `is_met_by` on every input;
- every case of `sdk/fixtures/fx/tier-policy-cases.json`;
- 100 000 random non-empty paths and calls, with a minimum count of allowed
  cases for each branch (open unknown target, unnamed and listed connections,
  proof of absence, chains of several functions).

## Findings about iii-fx-policy

- `PolicyGrade::Proven` says that a tier which requires it "refuses every call".
  It does not: an explicitly admitted unknown target with no effect passes
  through `unknown_open`, which checks no grade (see the lemma above).
- `check_scope` allows every call over an empty tier list (`tiers.first()?`).
  Only `ScopeLimit::new` prevents that. The model makes a non-empty list a
  precondition.

## Run

```console
cargo test -p iii-fx-core                 # normal toolchain, no Verus needed
cargo verus verify -p iii-fx-core         # the proofs; Verus version in verus-version.txt
```

Install Verus from its [releases](https://github.com/verus-lang/verus/releases),
then the toolchain it asks for (`rustup install <version>`). CI does the same in
`.github/workflows/fx-verus.yml`.
