# Proofs

The rules that everything else on a mesh leans on, written down so that a machine checks them for
every case, and not for the cases that somebody thought of.

| File | Rule | What is proved |
| --- | --- | --- |
| `Effects.lean` | What allows a call | The code of the evaluator is the rule as a person reads it. Nothing that an allowed call does is outside of a limit it runs under. A limit more never allows more. A call that reaches a function of which nobody says what it does is refused, unless a set names it. A call that does less passes wherever the greater one did. |
| `Identity.lean` | Who a worker is | An id stays with its worker, also while it is away, until the user removes it. Nobody else serves it. A token is one worker's. The report of an open mesh has exactly what a strict one refuses. |
| [`queue/proofs/Queue.lean`](https://github.com/iii-hq/workers/tree/main/queue/proofs) in the workers repository | What the queue promises | A message is in exactly one place until it is delivered or discarded, with every failed write and every killed worker between. What was delivered is not delivered again. Retries end. |

## How the code stays with the proofs

A proof is about a model, and a model can differ from the code. So each has a test in Rust that runs
the real code on thousands of steps made up at random, and keeps what it said in a `.trace` file.
`check.sh` checks the proofs, and asks the model about every line of the trace.

```sh
LEAN=~/.elan/bin/lean proofs/check.sh
```

- The Rust test fails: the code says something else than before. If that is on purpose, run the test
  with `UPDATE_PROOFS=1`, and then `check.sh`.
- `check.sh` names a line: the code and the model differ. One of them is wrong. Change the model only
  with the rule, and then the proofs have to hold again.

The comparison is a test, not a proof: it finds a difference that some of its cases reach. And the
proofs say nothing of what is around these rules: that a worker does no more than it says is checked
by its seal, and that the disk keeps what it took is up to the system.
