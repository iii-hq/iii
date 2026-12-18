---
title: 'How agent orchestration connects tools, state, and execution'
titleLines: ['How agent orchestration', 'connects tools, state,', 'and execution']
seoTitle: 'What Is Agent Orchestration and How Does It Work?'
description: 'Follow a refund request through the iii harness to see how agent orchestration connects tool calls, tracks task state, and pauses for human approval.'
pubDate: 2026-12-14
tags: ['agents', 'orchestration', 'harness', 'approvals', 'state', 'webhooks']
ogImage: ../../assets/blog/agent-orchestration/og.png
faq:
  - q: 'Is agent orchestration difficult?'
    a: 'The hard part is knowing where a task stands between model calls. A denied request, an approved but pending refund, and a confirmed refund need different next steps. Start with a single agent and a trace that lets you tell those states apart.'
  - q: 'Do I have to rewrite my app to add an orchestrated agent?'
    a: 'No. Start with an existing service or script. Connect it to the iii engine as a worker and expose the functions the agent needs. Existing clients can keep using the same routes if you preserve their API contract.'
  - q: 'When should one agent become several?'
    a: 'Use another agent when part of the task needs its own judgment, context, or permissions. A fraud reviewer might need records the refund agent should not see. Inventory checks and ledger updates can run in parallel as ordinary functions, so consider multi-agent orchestration only when you need a separate decision-maker.'
---

![How agent orchestration works: the refund walkthrough as a table of function calls, their gate decisions and results, with the approved payments::refund call highlighted.](../../assets/blog/agent-orchestration/banner.png)

Agent orchestration is the layer of application code between a language model and your systems. The model proposes an action, such as a tool call. The orchestration layer checks that action, runs it if it is allowed, records the result, and decides what happens next, including when an event arrives after the turn has ended.

A support agent looks up an order and its charge. Both calls succeed. Then it asks for a photo the customer sent 3 messages ago. The tools worked, but the refund is still stuck.

Agent orchestration keeps that refund on track. The iii harness is part of that application: the agent calls the same functions as the rest of your service stack.

In our refund example, the iii harness runs the turn loop and checks each proposed call against the session policy. The ADE, our web interface, shows which calls ran.

One turn can span more than one trace, and a webhook starts its own, so you connect the records by order, refund or session ID rather than trace ID. For the December 7, 2026 run, we used iii engine 0.26.0, harness 1.11.11, approval-gate 1.1.13, ade 1.11.12, http 0.23.7, state 0.23.5, llm-router 1.6.2 and provider-anthropic 1.3.8, with Claude Sonnet 5.5 at the lowest reasoning setting.

We built the test order and shop worker for this example. A worker is a process connected to the iii engine. Our worker called a local stand-in for Stripe, not the live API.

This example follows a single agent. For handoffs between agents, see [Multi-agent orchestration: coordinating LLM agents across languages, teams, and deployments](https://iii.dev/blog/multi-agent-orchestration/).

## What agent orchestration is

Agent orchestration connects a model's proposed actions to the code that checks and runs them. It tracks what has finished, what is waiting, and which event should move the task forward.

In a multi-agent system, orchestration also covers routing work and sharing context among agents. Here the handoff is between a single model and application code: the model can ask for a refund, but the application decides whether to issue it.

Knowing whether paths are fixed or model-chosen shapes how you design the system. [Anthropic describes the difference](https://www.anthropic.com/research/building-effective-agents) as workflows, where LLMs and tools are orchestrated through predefined code paths, versus agents, where LLMs dynamically direct their own processes and tool usage.

[Yao et al.'s ReAct paper](https://arxiv.org/abs/2210.03629) describes a model that updates its plan as it acts. ReAct outperformed the imitation and reinforcement learning baselines on ALFWorld and WebShop. A refund workflow can use both kinds of control: code checks the amount, while the model decides what to ask the customer after a denial.

## What orchestration connects

**Model calls** let the agent answer the user or propose a tool call. When the model asks for a tool, it supplies a name and arguments. The application still needs to validate them. For a [client tool](https://platform.claude.com/docs/en/agents-and-tools/tool-use/overview), application code runs the operation and returns a result.

For a provider-hosted server tool, the provider's infrastructure runs it. The walkthrough below uses client tools throughout, so each call runs inside the service stack that owns the data.

**Tools** are functions with a name, a description, and an input schema. The orchestration layer decides which tools this agent can see and which it can call. A function can be visible in a catalog without being callable in a session.

First check which tools the session may request. Then check the gate: its rules, mode, and any remembered approvals determine whether a request runs, waits for review, or is refused.

**State** outlasts a single model call. Keep 3 kinds of records separate. The transcript is the conversation history, covering what was said, what tools were called, and what came back. The task state is what finished, what is pending, and which external IDs (order IDs, charge IDs, refund IDs) tie the steps together.

The application's data lives in its own database, separate from both. The [context window](https://platform.claude.com/docs/en/build-with-claude/context-windows) is what the model actually receives on a given turn, including the system prompt, the tool definitions, a selection of messages, and the tool results.

That window can be a summary or a partial history, and it's not a durable task record. If the application does not write progress and external IDs to a persistent store, a restart or a long conversation can lose them.

**Events** can arrive after a turn ends. A customer might send a missing photo, a reviewer might release a held call, or a payment provider might report a refund status change. Route the event to the right task. It may need another model turn, or just an update to the order.

The loop connecting these pieces runs like this:

<figure>
  <img src="../../assets/blog/agent-orchestration/loop.png" alt="The orchestration loop as a flowchart. A request arrives, the application assembles context, and the model proposes an action. A policy check either allows it, which runs the handler; holds it, which waits for approval; or denies it, which returns a denial result. An approval runs the handler and a denial returns the denial result. Both paths record the result, and if the task is not done the loop goes back to assembling context. An external event, such as a webhook, an approval or a message, goes to an event handler that also feeds back into assembling context." width="2460" height="1960" />
  <figcaption>The orchestration loop. A policy check sits between every proposed action and its handler, and outside events re-enter the loop through their own handlers.</figcaption>
</figure>

The diagram shows the path for an event that needs another model decision. If a webhook only updates the order, its handler can finish without calling the model.

## Who decides and who executes each step

Use these 6 decisions to map your own workflow. The table describes a design, not a runtime's defaults.

| Step | Who decides | Who executes | What to record |
| --- | --- | --- | --- |
| Pick the next action | The model | The orchestration layer validates the request, and the selected handler runs only if permitted | Call, arguments, and result |
| Allow or refuse a call | Rules you wrote | The orchestration layer, before the call runs | The decision and the rule behind it |
| Authorize a refund when the shop requires human approval | A person | The gate releases the call; the refund handler executes it | The decision and time. If you need to know who approved the refund, record the reviewer's identity separately. |
| Mechanical checks (did all results arrive?) | Code | A function, with no model call | Input and output of the check |
| Start or resume work after an event | The application's routing rule, in response to an outside event | An event handler | The event and what it started |
| Stop the loop | Limits you set and the model's final answer | The orchestration layer | Why it stopped |

For client tools like the ones in the walkthrough, the model proposes an action, the application checks it, and a handler runs it. A fixed workflow picks the next step in code and skips the model for that decision. Use code for checks that have a right answer, such as whether the charge ID matched or all results arrived, and use the model for judgment calls that depend on context. The cost and variance argument for this division is covered in [Loop Engineering Is a Pattern, Not a Feature](https://iii.dev/blog/loop-engineering-is-a-pattern-not-a-feature/).

If a charge lookup keeps failing, the model may keep requesting it. Cap the number of turns, count repeated failures, and set a budget so the loop has a clear stopping point. [Anthropic's guidance on agents](https://www.anthropic.com/research/building-effective-agents) recommends an iteration limit and a way to pause for human input when the agent gets stuck.

## Where task state should live

A transcript summary might say that a customer requested a refund without saying whether it went through. After a restart, the application has to reload the facts the model needs for its next decision.

Keep the customer's messages in the transcript and the order in the shop database. Give the refund task its own record: the order and charge IDs, the current status, any pending approval, and the refund ID once the provider returns it.

Save an idempotency key, a unique operation ID and the refund parameters before sending the request, and send the operation ID in the refund's metadata. Record the refund ID when the provider returns it. A crash can occur after the provider acts but before the [local write commits](https://www.sqlite.org/transactional.html).

On restart, you need to reconcile that operation before issuing it again. For a Stripe refund, for example, the right approach is to retry the same logical request with the same idempotency key and parameters. [Stripe's idempotency documentation](https://docs.stripe.com/api/idempotent_requests) explains the 24-hour boundary for API v1: Stripe can prune a key once it's at least 24 hours old.

Reusing a pruned key creates a new request. If the outcome is still unknown after that window, retrieve the refund by ID. If you lost the ID, list the refunds for the charge and match the operation ID in their metadata before issuing another refund. Don't match on amount: 2 partial refunds can share a charge and an amount.

Save a pending approval before pausing the turn. If the application restarts, it can show the reviewer the same request without issuing the refund.

## What happens when a step can't run

Decide what the caller gets back in each failure case. A denial ends that attempt; a hold leaves the request pending. The responses below are design choices.

| Why the step can't run | What the orchestration layer should do | What the model gets back |
| --- | --- | --- |
| A rule forbids the call | Refuse it before it runs | A clear refusal it can plan around |
| It needs a person's approval | Persist the pending decision and make any timeout explicit | The decision or timeout reason when the call resumes (a pending turn need not receive a result yet) |
| A dependency is down or slow | Retry with backoff where it is safe, then fail | The error after retries, not a hang |
| The same call keeps failing | Stop repeating it | A prompt to change approach or report the blocker |
| Required input is missing | Ask the person | A result naming the missing field, so the model can ask the user |

Return a denial as a tool result, not an unhandled error. Knowing the refund was denied lets the model ask for more information or explain the decision to the customer.

A hold is different: the handler hasn't run, and there is no final decision to report. Pause the turn while the reviewer decides.

Save the held call before reporting it as pending. After a restart, recover that same call rather than creating a second refund request.

An approval gate can stop a call before it runs. If a call has already changed an external system, undoing it requires a separate action, if reversal is possible at all. For examples, see [What stops your coding agent from doing something it can't undo?](https://iii.dev/blog/what-stops-your-coding-agent-doing-something-it-cant-undo/)

## How to orchestrate a single agent

Make these 6 decisions when designing orchestration for a single agent.

1. **List the tools and their schemas.** Give each tool a name, a description of when to use it, and an input schema. Make sure the agent can discover the tool. If the task requires a specific one, name it in the instructions. (See steps 2 and 3 in the walkthrough.)
2. **Set what the agent may call.** Catalog visibility and execution permission are separate. Decide which functions are exposed to this session and which policy rules govern them. (See the setup in the walkthrough.)
3. **Decide which calls wait for a person.** Mark risky or irreversible calls for human approval before they run. The turn pauses while the approval is pending and resumes when the decision arrives. (See step 4 in the walkthrough.)
4. **Move mechanical checks into code.** Comparisons, ID matches, and existence checks have a right answer. Run them as plain functions and pass the result back as a tool result. Reserve model calls for decisions that require judgment. (See the signature, duplicate and status checks in step 7.)
5. **Store task state outside the context window.** Write progress, external IDs, and pending decisions to a durable store after each meaningful step. Load the relevant fields back when the conversation history is summarized, so the model has what it needs. (See the state writes in steps 2, 5, 6 and 7.)
6. **Connect outside events to handlers that start or resume work.** Webhooks, approval decisions, and new customer messages arrive outside the current turn. Each needs a routing rule that maps it to the right session and either starts a new turn or updates the pending state. (See steps 6 and 7.)

Trace the model's proposal and the handler's response. If a refund stalls, you should be able to tell whether the model never requested it, the gate held it, or the handler returned an error.

## Following one refund request through iii

We followed order 1042 from the first lookup to the refund confirmation. No request went to Stripe. `payments::get-charge` and `payments::refund` hit the local stand-in that keeps a refund per idempotency key and returns a pending refund, and the webhook is signed with a test secret using Stripe's `t=<timestamp>,v1=<HMAC-SHA256>` scheme.

**Setup.** Our Python shop worker exposes 4 functions to the agent: `orders::get`, `payments::get-charge`, `payments::refund` and `support::reply`. A separate function, `shop::stripe-webhook`, observes `http::on-request` for `POST /webhooks/stripe` with `public_webhook: true`. That route is served on the http worker's restricted listener, which is off by default and needs a `webhook_listener` entry (we used port 3112) in the http configuration.

The system prompt names those 4 functions. The session's function policy allows `*` and denies `approval::*`, `configuration::register`, `configuration::ensure`, `shell::workspace::*` and `state::set`. The [approval-gate](https://github.com/iii-hq/workers/tree/main/approval-gate) worker evaluates the calls the session policy permits. For this run, we set it to manual mode with these rules:

```json
{
  "default_mode": "manual",
  "rules": [
    "!approval::*",
    { "function": "orders::get", "action": "allow" },
    { "function": "payments::get-charge", "action": "allow" },
    { "function": "support::reply", "action": "allow" },
    { "function": "engine::functions::*", "action": "allow" },
    { "function": "state::*", "action": "deny" }
  ]
}
```

No rule matches `payments::refund`, so the gate held it for review under these manual settings. The `engine::functions::*` rule matters: the model calls `engine::functions::info` to read function contracts, and without a rule that call is the first thing the gate holds, before any refund. The rules also deny `state::*` to keep the model out of task state.

The shop worker saves progress with `state::set` into the `task` scope: `1042:order`, `ch_test_1042:refundId`, `1042:pendingInput` and `1042:refundStatus` (here 1042 is the sample order ID). The second turn used the session transcript. This run shows the state writes, not recovery after summarization or a restart.

| Step | Who decides | What runs | What the trace shows |
| --- | --- | --- | --- |
| 1. Request arrives | The customer. The app calls `harness::send`. | A new harness turn starts and the message is stored | A `harness::send` trace with the turn step, `approval::gate` and `provider::anthropic::stream` spans |
| 2. Look up order 1042 | The model | `orders::get` reads the order and the shop worker writes `task/1042:order` | `execute orders::get` in the same trace, with the input and output payloads on the span |
| 3. Check the charge | The model | `payments::get-charge` calls the Stripe stand-in | `execute payments::get-charge` in the same trace |
| 4. Request a refund; reviewer denies it | The model proposes `payments::refund` with `chargeId: ch_test_1042`, `amount: 4999`, `idempotencyKey: refund-1042`. A reviewer denies the held call. | The gate holds the call and the turn waits. After the denial the refund handler does not run, and the harness returns an `is_error` result carrying `denied_by: user` and the reviewer's reason. | One `approval::gate` span in the first trace returns `{"decision":"hold"}`, and the other 2 return `continue`. The denial resolves under its own `approval::resolve` trace, which has `harness::function::resolve` and no `payments::refund` span. |
| 5. Ask for a photo | The model | After the denial, the model called `support::reply` asking for a photo, and the shop worker wrote `task/1042:pendingInput` | The `support::reply` span in the denial trace |
| 6. Customer follows up about the photo; reviewer approves | The app calls `harness::send` with the same session ID for a new turn. The model proposes the refund again with the same key, the gate holds it again, and a reviewer approves. | `payments::refund` runs, the stand-in returns refund `re_test_1` as pending, and the shop worker writes `task/ch_test_1042:refundId` | A new `harness::send` trace with the second hold. The approval resumes the turn in an `approval::resolve` trace, which contains `payments::refund`, `support::reply` and a second `provider::anthropic::stream` span. |
| 7. A signed test webhook arrives | Test webhook sender | The route verifies the signature against the raw request bytes, maps the refund ID to order 1042, and on `succeeded` writes `task/1042:refundStatus` | A `POST /webhooks/stripe` trace with `http::on-request`, `shop::stripe-webhook`, the state calls and `shop::notify`. The workers involved are state, http and the shop worker's SDK, with no model span. |

We resolved each hold with `approval::resolve`, passing `decision=deny` with a reason, then `decision=allow`. After the denial the model's final message began with `FAILED: payments::refund was denied by policy`. The default prompt tells the model to report a denied function as a failed task. In this run it asked for the photo before sending that final message. Customize the prompt if your support workflow needs different wording.

**A note on the approval hold.** In harness 1.11.11, approval-gate holds do not expire. The harness's expiry sweep skips calls held by approval-gate (marked `held_by`), and the 30-minute `default_pending_timeout_ms` applies to other parked calls. A held call waits until a person resolves it or the turn or session is cleaned up. So check both the parked call in the session and `approval::list-pending` after a restart. The inbox lists only active holds, and resolution events are delivered at most once. These traces show a denial and an approval, not recovery after a restart.

**Order and refund handlers.** These examples simplify the Python worker. In the run, the refund handler called a local service. The excerpt uses an in-memory dictionary to show how the same key returns the same test refund. The shop functions persist task state through `state::set`, which takes a scope, a key and a value. `state_set`, `sget` and `sset` below are thin wrappers over `state::set` and `state::get` calls:

```python
# orders::get - reads the order, then records it as task state
def get_order(p):
    order = {"id": p["orderId"], "total": 4999,
             "chargeId": "ch_test_1042", "status": "paid"}
    worker.call({"function_id": "state::set", "payload": {
        "scope": "task", "key": f"{p['orderId']}:order", "value": order}})
    return order


# payments::refund - held by approval-gate for this session
def refund(p):
    if p["amount"] > 4999:  # mechanical check, no model involved
        return {"error": "amount exceeds charge"}
    # Stand-in for stripe.refunds.create(..., idempotency_key=...)
    r = REFUNDS.setdefault(p["idempotencyKey"],
                           {"id": f"re_test_{len(REFUNDS)+1}", "status": "pending"})
    state_set("task", f"{p['chargeId']}:refundId", r["id"])
    state_set("refund-orders", r["id"], "1042")  # lets the webhook find the order
    return {"refundId": r["id"], "status": r["status"]}
```

The idempotency key ties the refund request to order 1042, and the model supplies it because the system prompt says to use `refund-<orderId>`. In production, create and persist a key for each intended refund, not just for each order. For example, 2 partial refunds on the same charge are separate operations. Reuse the original key and parameters when retrying the same refund. A missing local refund ID doesn't prove Stripe never acted; reconcile the original request before sending a new one.

**The webhook handler.** The HTTP route invoked this handler in our run. To prohibit direct calls from the agent, deny them in the session policy. The handler listens for `refund.updated`. The confirmation observer runs after the status write:

```python
async def stripe_webhook(req):
    raw = await req["request_body"].read_all()      # exact bytes, not the parsed body
    sig = dict(x.split("=", 1) for x in req["headers"]["stripe-signature"].split(","))
    expected = hmac.new(SECRET, sig["t"].encode() + b"." + raw, hashlib.sha256).hexdigest()
    if not hmac.compare_digest(expected, sig["v1"]):
        return resp(400, {"error": "bad signature"})

    event = json.loads(raw)
    if event["type"] != "refund.updated":
        return resp(200, {"ignored": event["type"]})
    if await sget("webhook-seen", event["id"]):      # deduplicate on event ID
        return resp(200, {"duplicate": True})

    refund = event["data"]["object"]
    order_id = await sget("refund-orders", refund["id"])
    if order_id is None:                             # mapping not saved yet
        return resp(503, {"error": "unknown refund"})  # not marked seen, so Stripe retries
    if refund["status"] == "succeeded":
        await sset("task", f"{order_id}:refundStatus", "succeeded")
    await sset("webhook-seen", event["id"], True)    # mark seen after the work
    return resp(200, {"ok": True})


# Runs shop::notify when a task key is written with "succeeded"
worker.observe({"function_id": "state::on-changed",
                "filters": {"input.scope": {"$eq": "task"},
                            "input.new_value": {"$eq": "succeeded"}},
                "capture": ["input"]}, "shop::notify")
```

A webhook can arrive before the refund handler saves the refund-to-order mapping. Then the handler returns a 503 without marking the event seen, and Stripe retries the delivery later. In production, verify the signature with the Stripe SDK's `construct_event` on the original request body. A crash after the status write but before the seen-event write can cause another delivery to repeat the update.

The observer runs on every write of `succeeded`, even when the value hasn't changed. Make the notification idempotent. At-most-once delivery applies to each change, not to the whole refund. Track whether the notification went out separately from the refund's status in Stripe.

In our run, a replayed event ID returned `duplicate` and an unsigned request to the same route was rejected before the handler ran. A request to a private path on the restricted listener returned 404.

The webhook trace records the event, the state writes and the observer call. No model runs in the handler.

<figure>
  <img src="../../assets/blog/agent-orchestration/denied-refund-trace.png" alt="The ADE trace timeline for approval::resolve, trace c6d2aa03, 3.73 seconds and 143 spans. Under approval::resolve, harness::function::resolve starts a harness::turn step with ade context guidance, router::chat and provider::anthropic::stream spans, followed by approval::gate, support::reply and a second turn step. State get, set and delete spans and approval::on-pending-resolved run below. There is no payments::refund span." width="1959" height="508" />
  <figcaption>The reviewer's denial in step 4 (<code>approval::resolve</code>, trace <code>c6d2aa03…</code>). <code>harness::function::resolve</code> returns the error result, no <code>payments::refund</code> span appears because the handler never ran, and the model's next step is <code>support::reply</code>.</figcaption>
</figure>

<figure>
  <img src="../../assets/blog/agent-orchestration/approved-refund-trace.png" alt="The ADE trace timeline for approval::resolve, trace 77015625, 4.16 seconds and 159 spans. Under harness::function::resolve, harness::hook::on-pre-call, payments::refund and harness::hook::on-post-call run in sequence, then a harness::turn step with router::chat, provider::anthropic::stream, approval::gate and support::reply, followed by a second turn step. State and queue spans run below." width="1973" height="515" />
  <figcaption>The approved refund in step 6 (<code>approval::resolve</code>, trace <code>77015625…</code>). After the approval, <code>payments::refund</code> runs, then the resumed turn calls the model again (<code>provider::anthropic::stream</code>) and sends the customer a <code>support::reply</code>.</figcaption>
</figure>

<figure>
  <img src="../../assets/blog/agent-orchestration/webhook-trace.png" alt="The ADE waterfall for POST /webhooks/stripe, trace 4830f65e, 20.83 milliseconds, 10 spans and 3 workers. http::on-request runs shop::stripe-webhook, followed by two state::get spans, a state::set whose state::on-changed runs shop::notify, and a second state::set with its state::on-changed. No model span appears." width="1955" height="565" />
  <figcaption>The signed webhook in step 7 (<code>POST /webhooks/stripe</code>, trace <code>4830f65e…</code>). The handler reads the seen-event and refund-to-order keys, writes <code>refundStatus</code> (which runs <code>shop::notify</code> through the <code>state::on-changed</code> observer), then marks the event seen. Only state, http and the shop worker's SDK appear; no model span.</figcaption>
</figure>

To try this with your own functions, [install iii](https://iii.dev/docs/install) and choose **With LLM**. Send a request through one of your functions, then follow its trace in the ADE.

## Other common questions about agent orchestration

The refund example raises 3 practical questions.

### Is agent orchestration difficult?

The hard part is knowing where a refund stands between model calls. A denied request, an approved but pending refund, and a confirmed refund need different next steps. Start with a single agent and a trace that lets you tell those states apart. [The Four Loops, Clearly Explained](https://iii.dev/blog/the-four-loops-clearly-explained/) covers the loop structure decisions in depth.

### Do I have to rewrite my app to add an orchestrated agent?

No. Start with an existing service or script. Connect it to the iii engine as a worker and expose the functions the agent needs. Existing clients can keep using the same routes if you preserve their API contract. Our shop worker exposes 4 functions to the agent and handles the webhook separately.

### When should one agent become several?

Use another agent when part of the task needs its own judgment, context, or permissions. A fraud reviewer might need records the refund agent should not see. Inventory checks and ledger updates can run in parallel as ordinary functions. Consider [multi-agent orchestration](https://iii.dev/blog/multi-agent-orchestration/) when you need a separate decision-maker.
