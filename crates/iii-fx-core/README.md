# iii-fx-core (spike)

A verified model of `iii-fx-policy`: the grades and the allow/deny decision of
`evaluate(path, call)`, with [Verus](https://github.com/verus-lang/verus) proofs.

## What is proven

| Law | Proof |
|---|---|
| `run_grade` gives `enforced` only for a sealed, confirmed, uncapped function | `grade::run_grade` (ensures) |
| Below `enforced`, `run_grade` never passes the entry or the ceiling | `grade::run_grade` (ensures) |
| The chain grade is the lowest link, and `unknown` with no link | `grade::chain_grade` (ensures) |
| `unknown` meets no requirement; `proven` is never met | `lemma_unknown_meets_nothing`, `lemma_proven_is_never_met` |
| The cheapest covering tier passes exactly when some covering tier passes | `policy::item_passes` (ensures) |
| `check_scope` and `evaluate` equal the stated rule (`scope_allows`, `path_allows`) | `policy::check_scope`, `policy::evaluate` (ensures) |
| `delete` covers `write` covers `read` | `lemma_higher_level_covers_lower` |
| A path is an intersection: a scope more never widens | `lemma_path_is_an_intersection` |
| Inside a scope, a tier more never refuses | `lemma_more_tiers_never_refuse` |
| More evidence never refuses | `lemma_more_evidence_never_refuses` |
| An admitted unknown function authorizes no effect, io or connection | `lemma_unknown_admits_no_effect` |

## How the model is tied to the real code

The proofs hold for the model. `tests/model_vs_policy.rs` checks that the model
and `iii-fx-policy` decide the same:

- `run_grade` and `is_met_by` on every input;
- every case of `sdk/fixtures/fx/tier-policy-cases.json`;
- 100 000 random paths and calls.

The model answers allow or deny only. Which denial the real crate reports is not
modeled.

## Run

```console
cargo test -p iii-fx-core                 # normal toolchain, no Verus needed
cargo verus verify -p iii-fx-core         # the proofs; Verus version in verus-version.txt
```

Install Verus from its [releases](https://github.com/verus-lang/verus/releases),
then the toolchain it asks for (`rustup install <version>`). CI does the same in
`.github/workflows/fx-verus.yml`.
