# The models of durable calls

Two models in TLA+ of the protocol in
[`tech-specs/2026-12-24-durable-calls`](../../tech-specs/2026-12-24-durable-calls/README.md). TLC, the checker
of TLA+, goes through every order in which the steps, the crashes and the late messages can come.

| Model | What it is about |
|---|---|
| `DurableRun` | Work in steps. Each step does its effect, saves its record in State, queues the next step, and is done. A worker, State, the queue or the engine can die at any moment, and a try that took too long goes on beside the next one. |
| `DurableEvent` | A function with a durable observer. The function runs, its event is stored, the caller is answered, and the target gets the event. |

Run them with `./check.sh`. It takes about a minute and a half, and needs Java. `./check.sh large` runs bigger
sizes too, in some more minutes.

## What is checked

- **Nothing happens twice**: `EffectOnce`, `Once`.
- **What is called done stays done**: `DoneIsKept`, `OnlyForward`, `AnsweredIsStored`.
- **Nothing stops half way**: `NeverStuck`, `Finishes`, `Heard`.

Each safeguard of the design is a constant. The script also turns each one off, and fails if TLC finds nothing
wrong then. So the models can fail, and each safeguard is there for a reason that can be shown. Three of them,
`NextHasKey`, `OldRunRefused` and `QueueKnowsKeys`, only save work: the design holds without them.

`SaveRule` compares four ways for State to take a write. `compare` is `state::compare-and-set`. `any` is what
`state::set` does today, and it does not hold.

## What is not

- **The code.** The models are of the design. That the engine, the queue and State do what the models say is
  for tests, and for proofs of the code itself, as those in `proofs/lean`.
- **Any size.** TLC tries all orders of a small case: two steps and two faults, or three of one of them with
  `large`. It is not a proof for every number.
- **Power cuts.** A process dies and its disk stays as it was. Neither the queue nor State waits for the disk.
- **Things that keep going wrong.** The work ends once the faults do. A job that fails every time is
  dead-lettered, and somebody has to look.
