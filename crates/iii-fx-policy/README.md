# iii-fx-policy

`evaluate(path, call)` decides whether a chain of effects fits an ordered path of caller limits. The engine and compose can use this crate without running a worker, reading files or contacting the registry. It does not enforce anything on its own.

## Inputs and result

- A `ScopeLimit` has an origin and one or more named effect set blocks, in declaration order. Omit an unrestricted worker from the path: it adds no restriction and cannot clear an ancestor's limit. An empty path allows the call.
- `CallBuilder` collects the target, the effects of the chain, known connections and functions with missing evidence. Link functions with their earned grades and ceilings. The effective grade is the minimum after ceilings, or `unknown` when evidence is missing. `link_sealed` also takes whether the function's worker has a live seal now: only a `confirmed`, uncapped function under a live seal counts as `enforced` (`run_grade`). The seal's boundary is never an input. Add a missing function by ID with `unknown(id)`; a known empty effect list is not missing evidence. Do not turn an unidentifiable connection into an empty connection list: use `unnamed_connection()`, without supplying the address or a secret.
- The result is success or the first denying scope in path order. A grade denial carries the required grade, the effective grade and what required it. If equivalent effect set blocks would explain the same grade, the first written block wins. Sorting and deduplicating the call's items keeps the result independent of discovery order.

## How limits combine

Within one scope, effect sets add permissions **per effect**: an effect set that admits reads cannot lower the grade for a write admitted by another effect set. When several blocks admit the same effect, use the lowest applicable requirement. Across scopes, every scope must allow the call. `delete` covers `write` and `read`, and `write` covers `read` on the same resource. Omitted policy dimensions are closed. `io` is a separate permission with its own grade.

A listed connection requires at least `confirmed`, even if the effect set asks for less. If no connection is reported, a restricted connection policy still needs evidence of absence at `confirmed`; an unrestricted grant can discharge that proof at its own grade. A connection with no usable policy name requires `connects: all` **at the grade of a block that grants it**. The denial does not expose the address.

A known function with no effects must still meet a grade floor. An explicitly identified unknown target is different: every scope must admit its ID (or `unknown: all`). This exception does not award a grade, authorize an effect in a mixed chain or prove that a network-restricted function makes no connections. For example, a worker may admit `legacy::sync` with unrestricted connections, but a subsequent scope without that admission still refuses it. The built-in `read-only` requires `declared`; the built-in `enforced` admits no unknown functions. `enforced` is earned only through `run_grade`, never from JSON: a call summary or a file states at most `confirmed`. Nothing earns `proven`.

## Conformance tests

`sdk/fixtures/fx/effect set-policy-cases.json` contains language-neutral inputs. Each `cases` entry has `path`, `call`, and `expect` (`allow: true` or a structured `deny`). Each `validation_cases` entry names a type and an input that must not parse. Rust tests also exercise the builder and grade ceilings directly.

```console
cargo test --locked -p iii-fx-policy
```
