---
title: durable calls and durable observers
tagline: "durable is an option of call and of observe. One set of rules replaces enqueue, durable publish and the recovery code that workers write by hand, and a model checker has tried the rules in every order of crashes, timeouts and late messages."
date: 2026-12-24
tags: [engine, sdk, queue, observe, durability, tla]
status: draft
---

# Durable calls and durable observers

> Design. Status: **draft**, nothing here is built. The protocol is checked with TLC
> ([`proofs/tla`](../../proofs/tla/README.md)). It builds on
> [observe v2](../2026-10-29-observe-v2/README.md) and fills in the "durable observers" that
> [observe](../2026-10-13-observe/README.md) left for its phase 6.

## 1. In short

iii has two ways to make something run: `call` and `observe`. Both get one option.

```ts
// iii keeps trying until email::send has run, also if everything restarts meanwhile
await iii.call({ function_id: 'email::send', payload, durable: true })

// billing::charge hears of every order, also of those made while it was away
iii.observe('orders::create', 'billing::charge', { durable: true })
```

There is no queue to define first, no topic, and no other function to call.

## 2. Why

There are four ways to have something run later, and they promise different things:

| Today | Promise | Trouble |
|---|---|---|
| `call` with `Void` | may be lost | none, if you know it |
| `observe` | may be lost; forgotten when the engine restarts | nothing says so where it is used |
| `call` with `Enqueue` | runs, or is dead-lettered | the queue must be defined first; the function learns neither the job nor the attempt |
| `iii::durable::publish` with `queue::on-message` | runs, or is dead-lettered | no receipt; other names and numbers for the same things |

The last two are one thing with two sets of rules. `max_retries: 3` is four deliveries in one and three in
the other. A delivery may take 30 minutes in one and 30 seconds in the other.

What is missing is written again in each worker. In `iii-hq/workers`, 17 workers carry an
`idempotency_key` of their own, six define a queue when they start, and harness, workflow, eval, sentinel and
security-scan each have code that finds work that nobody goes on with. In harness that is one file of 766
lines.

And it does not hold. With the queue and State as they are, a job saved its record and was done, State was
killed before it wrote its memory to disk, and after the restart the record was back at the start while the
queue called the job done. Nothing would ever go on (2 of 2 runs).

## 3. The option

### 3.1 `call`

```ts
const { job_id } = await iii.call({
  function_id: 'email::send',
  payload,
  durable: {
    idempotency_key: `welcome-${user.id}`, // the same key again is the same job
    group: user.id,                        // one at a time and in order, for each user
    after_ms: 600_000,                     // not before ten minutes from now
  },
})
```

The call answers when the job is stored, not when it has run. If it could not be stored, it fails.

| Field | Default | Meaning |
|---|---|---|
| `idempotency_key` | none outside a job; inside one, see 4.2 | A call of the same function with the same key returns the job that there is, with `deduplicated: true`. Kept for 24 h after the job is done. |
| `group` | none | Jobs of one group run one at a time, in order. |
| `after_ms` | 0 | The earliest start. |
| `queue` | the function's own | A queue that is defined by name, as `Enqueue` uses today. |
| `retries` | 3 | Tries after the first. Then the job is dead-lettered. |
| `backoff_ms` | 1000 | The wait before the first retry. Each later one doubles it. |
| `timeout_ms` | 30 minutes | The time of one try. A worker that disconnects ends its try at once. |

A function can set its own defaults where it is registered, plus `concurrency`. The call wins over the
function, and an operator's `queue_configs` wins over both.

```ts
iii.registerFunction('email::send', send, { durable: { retries: 5, concurrency: 10 } })
```

The same in the other languages: `CallRequest::new(id, payload).durable(Durable::new().group(user))` in
Rust, `"durable": {"group": user}` in Python, `Durable: &iii.Durable{Group: user}` in Go.

### 3.2 `observe`

```ts
iii.observe('orders::create', 'billing::charge', { durable: true })
iii.observe({ function_id: 'orders::create', filters: { 'output.total': { $gt: 100 } } }, 'billing::charge', {
  durable: { retries: 5, group: 'output.customer_id' },
})
```

- **It is a subscription, and it stays.** Its id is the `id` option, or is made from the worker's name, the
  function, the target, the args and the filters. The instances of one worker share it, so each event goes to
  one of them. It ends with `dispose()`, or when no worker has come back for it for 7 days.
- **The caller's answer waits for the event.** `orders::create` answers its caller when the event is stored
  for every durable observer that wants it. A function with no durable observer pays nothing.
- **A topic is a function.** To publish is to call it, to subscribe is to observe it. A worker that announces
  something registers `orders::created` and calls it.
- `group` is a path in the event, since the observer does not see the event before.

### 3.3 Inside a job

```ts
async function send(input, ctx) {
  ctx.job // { id, attempt, idempotency_key }, or undefined when the call is not durable
}
```

A handler that returns is done. One that throws is tried again, unless the error says `retry: false`.

Work in steps needs no library. Each step ends with a durable call of the next one:

```ts
async function step(order, ctx) {
  await iii.call({ function_id: 'bank::charge', payload: order })
  await iii.call({ function_id: 'state::compare-and-set', payload: nextRecord(order) })
  await iii.call({ function_id: 'orders::step', payload: next(order), durable: true })
}
```

It can stop at any line. What was done is not done again, and what was not done is.

## 4. What makes it hold

### 4.1 The rules

The model needs these, and no other. Leave one out, and TLC finds an order of events that loses work, repeats
it, or leaves it half done for ever.

| | Rule | Who |
|---|---|---|
| 1 | What a job changes ignores a key that it has seen. | the function that is called |
| 2 | State answers a call made in a job when the write is on disk. | State |
| 3 | A late write does not undo a newer one: it is a `compare-and-set`, or State remembers the keys that it took. | State |
| 4 | A function answers when its events are stored. | the engine, or the SDK for a local call |
| 5 | The engine keeps its durable observers on disk, and has them before it takes a call. | the engine |
| 6 | An event carries the key of its call. When the call is made again, the event has the same key. | the engine |

Rule 3 is the one that is easy to miss. A try that took too long is still running when the next one starts,
and a write of it can be on its way. To remember only the last key is not enough: TLC finds the order in
which a newer write is between the two.

Three things that seem needed are not:

- to store the work, its record and the next job in one step. So State and the queue can stay apart;
- a queue that finds a key it has. It saves a second run, which rule 1 makes harmless. So RabbitMQ can serve;
- an engine that refuses the calls of an old try. That too only saves work.

### 4.2 Keys

Every call that a job makes carries a key, and the function that is called reads it as
`ctx.idempotency_key`. `stripe::charge` passes it on to Stripe. So a retry charges once, with no code in the
job.

Without one from the caller, the key is made from the job, the function, the payload, and how many equal
calls the job has made. Not from the place of the call in the job: two calls that run at once can change
places in a retry, and then one would be dropped as the repeat of the other.

So a retry that sends another payload makes another call. That matters after a call of a model, which can
answer differently each time. Such a job gives the key itself, until saved answers are there (section 8).

### 4.3 What it promises

- A durable call that answered will run, or be found in the dead letters.
- A caller that got the answer of a function can forget its events: every durable observer gets them.
- Each runs at least once. What a repeat changes is up to rule 1.
- **If a caller gets an error and does not call again, the function can have run with nobody hearing of it.**
  A durable call does call again. For another caller nobody can promise more: the crash can come right after
  the function's own effect.
- A crash of a process loses nothing. A power cut can: the queue and State do not wait for the disk itself.
- `redis` as the queue's adapter keeps nothing. There, `durable` is refused.

## 5. How it runs

- **Protocol.** A new `CallAction`, `durable`, with the fields of 3.1, and `durable` on `observe`. An engine
  that has it says so as the feature `durable.v1`. Without it the SDK fails the call with
  `DURABLE_NOT_SUPPORTED`, and never sends it as a plain one.
- **Engine.** It routes a durable call to `engine::queue::enqueue`, as `Enqueue` today. For a durable observer
  it does the same with the event before it answers. If the queue worker is restarting, it waits up to 5 s,
  then fails the call. It writes a durable observer to its data folder before it answers `observe`.
- **SDK.** A call of a function in the same worker does not pass the engine, so the SDK stores the events of
  its durable observers itself, before it answers. A worker that makes its own events with `Void`, as State
  does with `state::on-changed`, waits for them when a durable observer is there.
- **Queue.** Each function has its own queue, made with its first job. The key, the group and the attempt go
  with the job. RabbitMQ does not look for a key that it has: there a second job runs, with the same key, and
  rule 1 makes it harmless.
- **State.** Calls in a job are written as the queue writes: one line in a journal, then the answer. Other
  calls stay as they are.

## 6. What there is today

Nothing breaks, and nothing has to change at once.

| Today | Becomes |
|---|---|
| `CallAction.Enqueue({ queue })` | `durable: { queue }`, with the same answer as before |
| `iii::durable::publish` and `queue::on-message` | stay, on the same machinery. For new code, a function and a durable observer |
| `queue::define` | stays, for a queue that several functions share |
| `CallAction.Void` and `observe` | stay as they are: fast, and may be lost |

## 7. Laws and proofs

iii already asks a function what a repeat does, and grades the answer. That is what decides whether a job is
safe to try again:

| The function | A repeat |
|---|---|
| is proven to change nothing | is always safe |
| has the law `retry` | is safe while nobody else changes the same entries in between, as in a `group` with one writer |
| ignores a key it has seen | is safe |
| none of these | can do its work twice |

The third row is a new law, `keyed`: a second call with the same key changes nothing. It is declared, checked
by `fx::check` with two calls, or proven, like the others. iii never refuses a durable call for its grade. It
says once, where the call is made, that a retry can repeat the work.

## 8. The order of work

1. **The queue's own faults** (iii-hq/workers): a publish that says ok and stored nothing, messages lost
   when the queue restarts, and messages lost when an idle group ends. Needed whatever becomes of this design.
2. **`call` with `durable`**, `ctx.job`, and keys. `Enqueue` moves onto it.
3. **State**: rule 2, with a journal.
4. **`observe` with `durable`**. `state::on-changed` and the other sources of events follow.
5. **Workers drop their own recovery**: eval and sentinel first, then workflow, then harness.
6. **Saved answers.** A retry gets the answers that the earlier try got, with no second call. For a call of a
   model that saves money, and the retry goes on with the same words.
7. **The queue's store in Lean**, as State's: every job is waiting, running, done or dead-lettered, and never
   gone. The queue's store is already one function from a state and a change to the next state.

Each step is of use alone. Steps 2 to 4 come with the model in CI, and with a test that kills each process at
each of the model's steps.

## 9. Cost

| | Budget |
|---|---|
| A call that is not durable | unchanged: one field that is absent |
| A function with no durable observer | unchanged: the look at its observers is made today |
| A durable call | that of `Enqueue` today: 0.7 ms at the median, measured from Node |
| An event for one durable observer | one line in the queue's journal: 0.5 ms, measured as a publish |
| A State write in a job | one line in a journal. Such a line takes less than 0.01 ms, so the goal is under 0.1 ms on top |

Measured on two shared cores, with all processes on one machine. The benches in `engine/benches` decide, before
and after each step.

## 10. Considered and left out

- **One store for State and the queue**, to save the record and the next job in one step. The model does not
  need it, and it would tie the two together.
- **Tries that are shut out by the engine.** Neither needed nor enough: a write that has left the engine still
  arrives.
- **A workflow library**, with steps by name as others have. Section 3.3 gives the same with `call` alone, and
  one can still be built on it.
- **Exactly once.** Nobody can promise it for something outside iii. At least once with a key is what there
  is, and it is said so.
