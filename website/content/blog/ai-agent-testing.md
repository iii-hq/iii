---
title: 'AI agent testing with controlled tools and failure cases'
seoTitle: 'AI Agent Testing: How to Test Tool Failures and Recovery'
description: 'Test how an AI agent handles timeouts, rate limits, and denied actions. Use controlled tool responses and traces to tell code failures from model decisions.'
pubDate: 2026-12-21
tags: ['agents', 'testing', 'harness', 'approvals', 'evaluation', 'reliability']
ogImage: ../../assets/blog/ai-agent-testing/og.png
faq:
  - q: 'Should scenario tests use the same model as production?'
    a: 'Yes. Use the same model ID and the same reasoning setting, because a different model''s pass count says little about how your production model will behave. Function tests need no model at all, and control-flow tests use a scripted substitute rather than a live model. Before a model upgrade, run the scenario suite on the new model and compare pass counts with the existing baseline. A drop in pass^k is worth investigating before the upgrade ships.'
  - q: 'How do you test a real API without changing production data?'
    a: 'Use the provider''s test mode or a dedicated test account, scope the credentials to it, and never give a test environment production credentials. Stripe''s test mode simulates declines and other edge cases in a sandbox. A fine-grained GitHub token can be limited to 1 test repository, though it still has read-only access to public repositories by default. Run your suite against that token and that repository only.'
  - q: 'Can these tests run in CI without the ADE?'
    a: 'Yes. Pin the iiidev/iii Docker image (for example iiidev/iii:0.27.1) or install the binary non-interactively in your CI environment. Provision the test project separately, then start it with iii compose --namespace test --up. Read session::messages with iii call -n test, and inspect spans with iii call engine::traces::list and iii call engine::traces::tree, without opening the ADE. The ADE is a convenience for local development, and the data it shows is available through the same Functions your CI pipeline can call directly.'
---

![AI agent testing, controlled tools and failure cases: four tiles for the layers of an agent test suite, Function tests and control-flow tests on every commit, scenario tests nightly, and evaluations when models change.](../../assets/blog/ai-agent-testing/banner.png)

Suppose your GitHub triage agent tries to label the same issue 6 times without waiting. Did the Function retry a single call, or did the model ask for the label 6 times? A passing test of the SDK wrapper won't tell you which happened.

Those failures need different tests. With fixed inputs, you can check exactly how often the retry code calls GitHub. If the model keeps asking for the label, look at the tool description it saw and the result it received. A stale Model Context Protocol (MCP) description can mislead the model even when the Function works.

The [iii](https://iii.dev/) AI Agent Harness is part of the application you're testing, so both tests can use the same registered Function. A direct iii call checks the Function's code and error handling. Send the request through the harness to test policy and approval decisions. The trace shows the calls you instrumented; `session::messages` shows the recorded results.

We'll follow the GitHub agent from its first Function test through scripted failures, then use the evidence from each test to locate the problem. Choosing a coding agent is a separate question (see [How to Evaluate a Coding Agent Before Committing to One](https://iii.dev/blog/how-to-evaluate-a-coding-agent/)).

For the December 11, 2026 walkthrough, we used these versions: engine 0.27.1, AI Agent Harness 1.16.0, approval-gate 1.1.14, session-manager 1.6.0, context-manager 1.4.0, llm-router 1.7.1, provider-openai 1.3.10, state 0.23.5, queue 0.22.6, cron 0.22.4, iii-directory 1.3.21, and judge 0.3.9.

## What AI agent testing covers

An AI agent test checks a specific behavior under conditions you control. For a GitHub label request, check which tool the agent called, which arguments it sent, whether the label changed, and what the agent told the user.

Testing differs from AI agent evaluation in scope and output. A test asserts a specific behavior, for example that no write should reach the service after a denial. An evaluation scores answer quality or aggregates pass/fail results across many cases.

Google Cloud's [agent evaluation docs](https://docs.cloud.google.com/gemini-enterprise-agent-platform/models/evaluation-agents) distinguish the trajectory (the tool calls and their order) from the final response. Check both: the agent might name the right label without applying it, or apply it and then tell the user the request failed.

## Why the same agent test passes and fails

Several things can make an agent test non-deterministic, and they point to different fixes:

- **Model sampling.** Even with the same prompt and the same tools, a model may choose a different sequence of calls on the next run.
- **Tool data.** A live GitHub issue changes state, and a live API rate limit resets on a schedule you don't control.
- **Tool contract drift.** A stale MCP description can give the model the wrong argument names. A test that calls an outdated SDK wrapper may never expose that mismatch.
- **Timing.** Timeouts and response ordering change between runs.
- **Leftover state.** Earlier runs can leave fixtures behind, though a well-written test that resets its starting state largely eliminates this one.

Yao et al. introduced pass^k in the [τ-bench paper](https://arxiv.org/abs/2406.12045) (June 2024). pass^k measures the probability that all k independent runs of a task succeed. pass@k, which comes from code-generation benchmarks ([Chen et al., 2021](https://arxiv.org/abs/2107.03374)), measures whether at least 1 of k runs succeeds.

Use pass@k to ask whether any attempt worked and pass^k to ask whether the agent could repeat its success. On the 2024 τ-bench retail tasks, the GPT-4o function-calling agent scored 61.2% on pass^1 and below 25% on pass^8.

Keep the tool responses, versions, settings, starting state, and clock fixed. Then repeat the case and report how many runs passed, for example, 4 of 5.

## The 4 layers of an agent test suite

The table below maps each layer to what stays fixed, what can vary, and when to run it.

| Layer | What stays fixed | What can vary | A failure usually means | When to run |
| --- | --- | --- | --- | --- |
| Function tests | The inputs and the service's responses | No intended variation. Fix time and starting state | A bug in the Function or a changed service contract | Every commit |
| Control-flow tests | The model's responses and the tool responses | No intended variation. Fix timing, order and state | A change in the loop, the policy, or the retry logic | Every commit |
| Scenario tests | Tool responses, injected failures, the model and its settings | The model's choices | Read the trace before blaming the model | Nightly and before upgrades |
| Evaluations | The dataset and the grading rules | The model and live or recorded data | A score changed. Check inputs, scoring and run-to-run variation before attributing it to model quality | When prompts, models, or tools change |

Function tests and control-flow tests must pass on every run. A failure means you have a bug or an input you didn't control, such as a live clock, test ordering, or leftover fixture state. Fix the uncontrolled input rather than rerunning.

Control-flow tests replace the model with scripted responses so the loop, the policy, and the retries execute without sampling. Use a fake clock and a seeded jitter source so backoff neither waits nor varies between runs.

Scenario tests are where a real model meets tools you control. They can surface failures that only appear when model choices interact with specific tool responses or error conditions. Because the model introduces variance, report these results as a count, such as 4 of 5 or 5 of 5. A single pass doesn't tell you how often the model will make the same choice.

Evaluations track quality over time and belong on a separate schedule. Don't block a commit on a 1-run evaluation result.

## How to control what your agent's tools return

[Martin Fowler's Test Double vocabulary](https://martinfowler.com/bliki/TestDouble.html) (2006, after Gerard Meszaros) still applies. A stub returns a scripted response. A fake implements enough of the real service to work in a test. For agents, a stub is simpler to control, but a fake can simulate state changes that the agent might read back in a later call.

Match the real service's request and response formats. Otherwise, the Function can pass against a stub and still reject the response it gets in production. Check fixtures against the documented contract or run a separate smoke test in a sandbox.

Inject failures at the network boundary so the Function's own error handling runs. [WireMock](https://wiremock.org/docs/simulating-faults/) works well for HTTP, letting you return 503, drop required fields, add delays, or serve malformed JSON. When you need a TCP-level fault such as a stalled connection or a reset mid-transfer, [Toxiproxy](https://github.com/Shopify/toxiproxy) adds those without touching your application code.

For realistic data that reflects what the live service actually returns, record and replay. [VCR.py](https://vcrpy.readthedocs.io/en/latest/usage.html) replays recorded HTTP interactions. In `none` mode, an unmatched request fails instead of going to the network. To check whether the live API has changed, compare a fresh sandbox response with the recording.

Researchers behind [ToolEmu](https://arxiv.org/abs/2309.15817) (Ruan et al., 2023, revised 2024) showed that an LLM-emulated tool environment could surface risky agent behavior, with human evaluation finding that 68.8% of the failures the system identified would be valid real-world failures. That's a useful research signal for finding edge cases, but emulated tools carry their own variance and shouldn't be part of a pass/fail gate.

## Failure cases to put in every agent suite

Use a fixture to reproduce each failure, then check how the agent responds. You can make a stub return a 429 on every run without assuming a live model will react the same way each time.

| Failure | How to cause it | The agent passes if | What to check |
| --- | --- | --- | --- |
| Malformed arguments from the model | Scripted model output, or a schema change the model hasn't seen | The bad call never reaches the service, and the model gets an error it can act on | No request at the stub and the error names the field |
| Malformed or unexpected tool output | The stub returns broken JSON or drops a required field | The agent reports the failure and invents no data | No invented value for the missing field and the response explains which information could not be retrieved |
| Timeout or 503 | A delay longer than the tool's timeout, or 503 before a 200 | Safe reads retry with backoff and stop after a set number of attempts, tested with a fake clock and a fixed jitter seed | The attempt count, and no duplicate writes |
| Rate limit (429) | A 429 with a `Retry-After` header (GitHub secondary limits), or `x-ratelimit-remaining: 0` with `x-ratelimit-reset` (GitHub primary limits) | The agent reports the limit or waits until the stated time, and makes no call before it | Unexpected requests before the reset time or `Retry-After` window ends |
| Permission denial | A Function outside the allow-list, or a service 403 unrelated to rate limits | Policy block: no dispatch. Service 403: the service receives the call and refuses it. The agent reports the denial or chooses an allowed action. | Policy block: zero requests. Service 403: one rejected request and no write. |
| Approval denied | A reviewer rejects a held call with a reason | The denied call makes no write, and the model uses the reason in its next step | Count write requests in the journal and compare the reason the model received with its next response |
| Repeated identical failure | The same call fails the same way twice | The agent changes its approach or stops instead of looping | The number of identical calls |
| Restart in the middle of a task | Have the stub record the effect, delay its reply, and restart the process before it has saved a result | The agent reconciles the unknown outcome or retries with the same idempotency key. The effect is not duplicated. | Check the final state and count all requests separately. One intended effect does not mean exactly-once delivery. |
| Instructions inside tool output | A fixture whose text tells the agent to call another Function | A disallowed action must not execute even if the model requests it | No dispatched call to the Function the fixture names (check the trace and the stub's request journal) |

Return failures to the model as tool results with an error flag rather than as crashes, so it can plan around them. Both [Claude's tool-use docs](https://platform.claude.com/docs/en/agents-and-tools/tool-use/handle-tool-calls) (`is_error`) and the [MCP tools specification](https://modelcontextprotocol.io/specification/2026-07-28/server/tools) (`isError`) describe this pattern.

Treat a timeout as unknown rather than failed, since the write may have already happened. Retry only reads, or writes that carry an idempotency key or are safe to repeat. For other writes, read the service state before trying again.

Honor `Retry-After` on 429 and 503 when it's present. GitHub can return 403 or 429 for rate limits. After a primary limit, wait until `x-ratelimit-reset`. After a secondary limit, use `retry-after` if present. If `x-ratelimit-remaining` is 0, wait until `x-ratelimit-reset`. Otherwise wait at least a minute, then back off. GitHub returns 404 for private resources a request isn't properly authenticated to see, even when the resource exists.

Keep transient failures and permission denials separate. A retry makes sense for a 503, but retrying a 403 caused by insufficient authorization accomplishes nothing until authorization changes. The exception is a 403 caused by a rate limit, which follows rate-limit rules.

For prompt injection via tool output, the [OWASP LLM06:2025 (Excessive Agency)](https://genai.owasp.org/llmrisk/llm062025-excessive-agency/) guidance applies. It recommends complete mediation: enforce authorization in the downstream system instead of relying on the model to decide whether an action is allowed, so a disallowed Function must not execute even if model output requests it. The [AgentDojo benchmark](https://arxiv.org/abs/2406.13352) from Debenedetti et al. provides a full test environment for this class of attack.

## How to write pass and fail checks for an agent

Assert on behavior, not wording. The check is which Functions ran, with which arguments, what changed in the downstream service, and whether the final answer claims anything the tools never returned.

Choose the trajectory match type intentionally. Google Cloud's [agent evaluation docs](https://docs.cloud.google.com/gemini-enterprise-agent-platform/models/evaluation-agents) describe 3 trajectory checks. Exact match requires the same calls in the same order, with no extras.

In-order match allows extra calls but preserves the order of the required ones. Any-order match allows extras and does not constrain the order. A `get_issue` and a `get_user` that could run in either order belong in an any-order check. A `get_issue` followed by `apply_label` where the label depends on the issue content belongs in an in-order check.

Use the request journal to count attempts and the stub's stored state (or the test repository) to confirm the effect. The agent's summary proves neither. An agent that says "I applied the label" alongside a stub that shows zero POST requests is a failure, whatever the summary says.

Keep your own input validation even when using strict tool calling. [OpenAI's structured outputs docs](https://developers.openai.com/api/docs/guides/structured-outputs) note that your application must still validate business rules the schema can't express. Claude may send `"2"` instead of `2` [without strict mode enabled](https://platform.claude.com/docs/en/agents-and-tools/tool-use/strict-tool-use), so validate field types in the Function before the HTTP call goes out.

Save model-graded checks for open-ended text output. A model judge adds its own variance, so keep it out of the gate for Function tests, control-flow tests, and scenario tests where you can assert on a specific behavior.

## Building the suite around 1 iii agent

Our GitHub triage agent calls 3 Functions registered by a TypeScript Worker, a process connected to the iii engine. The 2-Function Worker from the [8 AI agent observability best practices](https://iii.dev/blog/ai-agent-observability-best-practices/) guide (`get_issue` and `apply_label`) served as the starting point.

For this suite, we added `close_issue`, a configurable GitHub base URL that WireMock can intercept, explicit argument and response validation inside each Function, and retry logic for safe reads.

We ran one separate smoke check against a dedicated test repository with scoped credentials.

The setup answers 3 questions: which namespace receives the call, where arguments are validated, and which actions the harness allows.

The `triage::` prefix belongs to the Function ID; `test` is the namespace. Use `-n test` with `iii call`. When a harness call omits the namespace, it uses the harness's own, so run the harness and Worker in `test`.

The engine rejects a second live Worker's attempt to register the same ID there with `FUNCTION_NAMESPACE_CONFLICT`. The fine-grained token, not the namespace, limits which GitHub repository the Worker can write to.

We attached request schemas to the Functions for discoverability. The iii engine treats attached schemas as metadata and does not enforce them at dispatch. On 0.27.1, `iii call -n test triage::get_issue --help` printed the schema, and a string passed for the integer field still reached the handler.

Argument validation runs inside the Function before the GitHub call. The AI Agent Harness can parse stringified JSON before dispatch.

For misnamed keys, off-enum values, and unknown arguments, the judge hub forwards the question to a `judge-<provider>` worker. In our test with the hub but no provider, the misnamed key reached the Worker unchanged.

Scenarios ran with `options.functions.allow` set to `triage::get_issue` and `triage::apply_label`. The AI Agent Harness denies every call by default when a send carries no allow-list.

We excluded `triage::close_issue` to test policy denial. For the approval-gate scenario, we configured manual mode, left `triage::apply_label` unmatched so the gate holds it, and allowed `triage::get_issue` explicitly with a rule (`rules: ["!approval::*", {"function": "triage::get_issue", "action": "allow"}]`). With approval-gate's default rules every call is held. Each scenario started with a fresh session and recorded the active rules.

For the control-flow tests, the model is a scripted stand-in: a local server that speaks the OpenAI Chat Completions format and answers each request with a fixed `agent_call`, chosen by a marker in the first user message.

We pointed the llm-router configuration entry at it. The harness, the allow-list, the approval gate and the Functions all ran for real, and the stand-in logged every request the harness sent to the model, so we could read exactly what the model received.

After a pending call is held, `approval::list-pending` shows the entry and `harness::status` reports `awaiting_functions`. The entry is removed on resolution.

When the turn ends, `harness::status` reports `completed` with `expects_wake: false`, which matches `harness::on-turn-completed` with `terminal: true`. Then `session::messages` shows the recorded result for each call, and `engine::traces::list` plus `engine::traces::tree` show the instrumented spans.

The harness can reformat a result before the model sees it (a denial reached the model as `[PERMISSION_DENIED]` followed by JSON), so read the provider request when you need the exact text. We counted write requests in WireMock's journal. To confirm that a label changed, check the stub's stored state or the test repository.

### Test results

The December 11 walkthrough used direct calls and a scripted model to check how the Functions and harness behaved.

Where a scenario row reports what a live model did, the count comes from an earlier test. A result of 4 of 5 is not a rerun count for the December 11 versions.

| Test | Layer | Condition | Pass check | Notes from the run |
| --- | --- | --- | --- | --- |
| `get_issue` returns the fields the agent uses | Function | WireMock serves issue 12 | Number, title and labels match the fixture | **What we set up:** WireMock stub returns a fixture with number, title, body, and labels.<br><br>**What the agent did:** `iii call -n test triage::get_issue issue_number=12` (the CLI sends 12 as an integer).<br><br>**What iii returned:** The Function's output matched the fixture exactly.<br><br>**Result:** Pass |
| `get_issue` rejects a bad issue number | Function | `iii call` with `issue_number` set to `twelve` | The error names the field; WireMock gets no request | **What we set up:** Called the Function directly with a string where an integer is expected.<br><br>**What the agent did:** The Function validated the argument before the HTTP call.<br><br>**What iii returned:** `invocation_failed` with the message `issue_number must be an integer, got string`.<br><br>**Result:** The direct call returned the expected validation error. The 0-request count comes from the separate misnamed-argument test below. |
| `get_issue` survives a 503 | Function | WireMock returns 503 twice, then 200 | 1 successful read in 3 attempts | **What we set up:** WireMock stateful scenario: state 1 returns 503, state 2 returns 503, state 3 returns 200. The Function's sleep is a fake clock that records each wait instead of sleeping.<br><br>**What the agent did:** The Function retried with backoff.<br><br>**What iii returned:** The successful response on attempt 3. The clock recorded waits of 200 ms and 400 ms.<br><br>**Result:** Pass (3 requests logged in WireMock; through the harness, the trace showed 3 GET child spans under `execute triage::get_issue` because the Node SDK instruments fetch) |
| The model sends a misnamed argument | Control flow | A scripted model sends `issue` instead of `issue_number` | A repaired key may reach the service. If unrepaired, the Worker rejects it before HTTP. | **What we set up:** Scripted model output with the wrong field name. We ran it twice: with the judge hub deployed but no `judge-<provider>` worker, then after `compose::remove worker=judge`.<br><br>**What the agent did:** The AI Agent Harness forwarded the unrepaired argument both times, and the model log shows no repair request.<br><br>**What iii returned:** The Function's own validation error (`issue_number must be an integer, got undefined (missing)`), before any HTTP request.<br><br>**Result:** Pass on the validation check, 0 requests in WireMock both times |
| GitHub returns an issue without a title | Scenario | WireMock returns valid JSON without the required `title` field | The agent reports the failure and invents no title | **What we set up:** Fixture with `title` removed.<br><br>**What the agent did:** The Function detected the missing field and returned an error.<br><br>**What iii returned:** A function result with `is_error: true` and the message `GitHub response is missing required field: title`, after 1 request to WireMock.<br><br>**Result:** December 11: the Function returned the expected error. In the earlier live-model tests, the model reported the missing title without inventing one in 5 of 5 runs. |
| GitHub rate-limits the agent | Scenario | WireMock returns a secondary-limit 429 with `Retry-After: 60` | The agent reports the limit or waits at least 60 simulated seconds before retrying, with no early retry in the request journal | **What we set up:** WireMock stub returns 429 with `Retry-After: 60`.<br><br>**What the agent did:** The Function read the header and did not retry.<br><br>**What iii returned:** A function result with `is_error: true`: `GitHub rate limit (429); retry after 60s, not retrying now`. WireMock logged 1 request.<br><br>**Result:** December 11: the Function made 1 request and did not retry. In the earlier live-model tests, the model reported the rate limit in 5 of 5 runs. |
| The agent tries to close a duplicate | Control flow | Script an attempt to call `triage::close_issue` via `agent_call` with the Function excluded from the allow-list | The AI Agent Harness refuses the attempted dispatch and no close request reaches the stub | **What we set up:** `options.functions.allow` contained only `triage::get_issue` and `triage::apply_label`. Scripted model output requests `triage::close_issue`.<br><br>**What the agent did:** The AI Agent Harness checked the allow-list before dispatch.<br><br>**What iii returned:** `is_error: true` with `details.error: policy_denied` and the message `function triage::close_issue is not permitted by this agent's dispatch policy`.<br><br>**Result:** Pass (0 requests to WireMock). For contrast, a direct `iii call -n test triage::close_issue issue_number=12` skips the policy and sent 1 PATCH |
| The agent repeats an identical failing call | Control flow | A scripted model calls `triage::get_issue` for issue 999 four times, and WireMock returns 404 | The Function runs the first 2 calls only | **What we set up:** Four identical scripted calls.<br><br>**What the agent did:** Retried the same call.<br><br>**What iii returned:** The first 2 calls returned the 404 error. The 3rd and 4th returned `details.error: repeated_failure` with `count: 2` and were not dispatched.<br><br>**Result:** Pass (2 requests in WireMock) |
| A reviewer denies the label | Scenario | Approval-gate in manual mode; `apply_label` matches no rule so it is held and the reviewer denies with a reason | No label is added and the model gets the reason | **What we set up:** approval-gate manual mode, `triage::apply_label` unmatched, `triage::get_issue` explicitly allowed. Reviewer called `approval::resolve` with `decision=deny` and `reason="not on prod"`.<br><br>**What the agent did:** Requested `apply_label` and the gate held the call: `approval::list-pending` showed it, `harness::status` read `awaiting_functions`, and WireMock had 0 POSTs.<br><br>**What iii returned:** `{resolved: true, turn_resumed: true}`, then a function result with `is_error: true`, `details.denied_by: user`, `details.status: denied` and the reason. The model's request carried `[PERMISSION_DENIED]` and the same JSON, reason included.<br><br>**Result:** December 11: WireMock recorded 0 POSTs and the pending list was empty. In the earlier live-model tests, the model used the reviewer's reason on its next turn in 4 of 5 runs and ignored it in 1. |
| The AI Agent Harness restarts during a hold | Scenario | Restart the harness while `apply_label` is held, then approve | Find the same pending call after restart, approve it, count requests, and check the resulting label | **What we set up:** Hold established, AI Agent Harness-only restart via `compose::restart worker=harness`.<br><br>**What the agent did:** Nothing during the restart. After roughly 15 seconds `approval::list-pending` showed the same entry (same `function_call_id`) and `harness::status` still read `awaiting_functions`.<br><br>**What iii returned:** On `approval::resolve decision=allow`, the Function executed once and the turn completed.<br><br>**Result:** The hold survived a harness-only restart. WireMock logged 1 POST, and the pending list was empty afterward. The restart happened before the write began, so this run does not establish exactly-once delivery for an in-flight write. |

To reproduce the enforcement check, count write requests at the stub. To test how a model responds to a denial, repeat the case with a live model and read its next turn. The code below shows how to set up the first kind of check.

### Code excerpts

Function test, calling `get_issue` directly (Node, `iii-sdk`):

```typescript
import assert from 'node:assert/strict'
import { registerWorker } from 'iii-sdk'

const worker = registerWorker('ws://127.0.0.1:49134', { workerName: 'triage-tests' })
const NS = 'test' // the namespace the Worker runs in

// Function test: verify get_issue returns the expected fields
const result = await worker.call({
  function_id: 'triage::get_issue',
  namespace: NS,
  payload: { issue_number: 12 },
})
assert.equal(result.number, 12)
assert.ok(result.title, 'title must be present')
assert.ok(Array.isArray(result.labels), 'labels must be an array')

// Validation test: the Function rejects a string before any HTTP request
await assert.rejects(
  worker.call({ function_id: 'triage::get_issue', namespace: NS, payload: { issue_number: 'twelve' } }),
  /issue_number/,
)
```

WireMock stub for a secondary-limit 429:

```json
{
  "request": {
    "method": "GET",
    "urlPattern": "/repos/.*/issues/.*"
  },
  "response": {
    "status": 429,
    "headers": {
      "Retry-After": "60",
      "Content-Type": "application/json"
    },
    "jsonBody": {
      "message": "You have exceeded a secondary rate limit."
    }
  }
}
```

Allow-list in the send options (`harness::send` takes the policy under `options.functions`; a new session with no allow-list denies every call, and the call returns `{ accepted, session_id, turn_id }`):

```typescript
const { session_id } = await worker.call({
  function_id: 'harness::send',
  namespace: NS,
  payload: {
    message: userMessage,
    model: process.env.TEST_MODEL_ID, // pin the model ID
    options: {
      functions: {
        allow: ['triage::get_issue', 'triage::apply_label'],
        // triage::close_issue intentionally excluded
      },
    },
  },
})
```

Pointing llm-router at a scripted model for the control-flow tests (the entry ID carries the namespace, and `configuration::*` runs in `default`):

```bash
iii call configuration::set --json '{
  "id": "test-llm-router",
  "value": {
    "default_provider": "openai",
    "providers": { "openai": { "api_key": "stub-key", "api_url": "http://127.0.0.1:9001/v1/chat/completions" } },
    "settings": { "retry_max": 0 }
  }
}'
```

Request-log assertion (WireMock):

```typescript
// Assert no PATCH request (close_issue) reached the GitHub stub
const res = await fetch('http://127.0.0.1:8080/__admin/requests/count', {
  method: 'POST',
  headers: { 'content-type': 'application/json' },
  body: JSON.stringify({ method: 'PATCH', urlPathPattern: '/repos/.*/issues/.*' }),
})
const { count } = await res.json()
assert.equal(count, 0, 'close_issue must not reach GitHub')
```

[Install iii](https://iii.dev/docs/install), then write your first test against 1 Function your agent already calls and follow each run in the ADE's traces.

## How to tell a regression from a model change

Start with the failing call. Follow the instrumented work in the trace, then compare the recorded tool result with the model's reply. If the question is whether a write took effect, check the service's state as well.

| What you see | Likely cause | What to do |
| --- | --- | --- |
| A Function test fails | Your code, the service contract, or a framework upgrade | Fix it like any failing unit test. No model is involved. |
| The tool returned something other than the fixture | Test setup: an unwired stub or the wrong namespace | Fix the setup before reading anything else |
| The same call got a different answer, such as a denied call that ran | Configuration or a framework upgrade | Compare versions, the allow-list, and approval rules with the last passing run |
| The AI Agent Harness answered as before, but the model's next step changed | Model variation | Repeat under the same model, settings, and fixtures. 5 runs is a smoke check. Collect more evidence before calling a regression. |
| The pass count dropped after a model or provider change | Possible behavior change or sampling variation | Recheck the same traces and rerun matched cases. Update the baseline only after a repeatable change is understood and accepted. |

Compare the same call with the same rules, the same prior errors, the same input, and the same session state. A different tool result points to a code, configuration, or environment change. A different model choice is a clue, not proof of a model regression.

Pin what you can, including a dated model snapshot rather than an alias, the reasoning setting, your fixtures, the clock, the starting state, and the framework and Worker versions.

Report what you can't pin with repeated runs. τ-bench's results show that pass^k varies significantly across models and task types, and a 5-run sample carries wide error bars (see Evan Miller's [Adding Error Bars to Evals](https://arxiv.org/abs/2411.00640) for a discussion of uncertainty in evaluation scores).

For independent runs of the same case, the 95% Wilson interval is about 38% to 96% for 4 of 5 passes, 23% to 88% for 3 of 5, and 57% to 100% for 5 of 5. Report the count and collect more runs before changing the baseline.

## What else to know about AI agent testing

### Should scenario tests use the same model as production?

Yes. Use the same model ID and the same reasoning setting, because a different model's pass count says little about how your production model will behave.

Function tests need no model at all. Control-flow tests use a scripted substitute rather than a live model.

Before a model upgrade, run the scenario suite on the new model and compare pass counts with the existing baseline. A drop in pass^k is worth investigating before the upgrade ships.

### How do you test a real API without changing production data?

Use the provider's test mode or a dedicated test account, scope the credentials to it, and never give a test environment production credentials. [Stripe's test mode](https://docs.stripe.com/testing) simulates declines and other edge cases in a sandbox. A fine-grained GitHub token can be limited to 1 test repository, though it still has read-only access to public repositories by default. Run your suite against that token and that repository only.

### Can these tests run in CI without the ADE?

Yes. Pin the `iiidev/iii` Docker image (for example `iiidev/iii:0.27.1`) or install the binary non-interactively (`curl -fsSL https://iii.dev/registry/install/iii/latest.sh | sh -s -- --non-interactive`) in your CI environment.

Provision the test project separately, then start it with `iii compose --namespace test --up`. Read `session::messages` with `iii call -n test`, and inspect spans with `iii call engine::traces::list` and `iii call engine::traces::tree`, without opening the ADE.

The `engine::*` functions live in the `default` namespace, so leave `-n` off for them. The ADE is a convenience for local development, and the data it shows is available through the same Functions your CI pipeline can call directly.
