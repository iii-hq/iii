---
title: 'The Four Loops, Clearly Explained'
description: 'Loop engineering is a pattern, not one right answer. Four agentic loops -- turn-based, goal-based, time-based, and proactive -- differ only in what starts a run and what decides the work is done. Each one is a distributed-systems pattern you already know, built on iii with the same one primitive: functions you call and observe.'
pubDate: 2026-07-30
author: 'Mike Piccolo, Founder & CEO of iii'
tags: ['agents', 'architecture', 'harness', 'loops', 'observers', 'workers']
ogImage: ../../assets/blog/the-four-loops-clearly-explained/banner.png
---

![The Four Loops, Clearly Explained -- turn-based, goal-based, time-based, and proactive loops on one loop system bus, mapped to exploratory, measurable, recurring, and standing work.](../../assets/blog/the-four-loops-clearly-explained/banner.png)

From how loop engineering is being talked about online, it may seem that
there is just one way to do it right. But in reality, loop engineering is
just a pattern, and there are a number of ways to implement it, with
different levels of ownership on the user vs the orchestrator.

(Interested in more background on loop engineering?
[Read this post](https://iii.dev/blog/loop-engineering-is-just-software-engineering/)
first.)

Each approach to loop engineering is different on two parameters: what
**starts a run**, and what **decides the work is done**.

In a hand-run AI assistant chat session, you both start runs by writing
prompts, and decide when work is done by evaluating whether the output meets
your expectations. Loop engineering is the discipline of moving the
responsibility for starting runs and deciding you're done *out of your head*
and *into a system* that runs without you.

In this article, we show how you can implement four different types of
agentic loops using iii.

> _This post was updated to match iii’s current, optimized execution model._

## Background: Functions, call and observe

iii has one primitive, the Function, and two operators: call and observe.

**Workers host functions. Observing a function runs another function when it
runs. The engine routes between them.**

While in many harnesses loops are a separate concept, in iii you get agentic
loops when you register an observer that notifies an agent session, and that
notification starts the next agent turn.
Therefore, with iii, **every type of agentic loop is a traditional
distributed-systems pattern you already know,** simply including an LLM turn
as part of a run.

## The base case

Before the four types of loops, it helps to name the thing they're all
working around. A turn is one pass through the agent: it reads context,
calls functions, and ends when the model ends it.

The turn ending means the *model* decides it's done for now and can't
proceed, but not necessarily because *the task is done*. It could be that it
needs more input from a user or a loop to continue.

## 1. Turn-based: you are the loop

**Starts with:** a prompt you write.

**Ends when:** you say so.

Here is the turn-based loop running end to end:

<iframe src="https://www.youtube-nocookie.com/embed/6jjjA1mQSj0" title="Implementing a Turn-Based Agentic Loop in iii" allow="accelerometer; autoplay; clipboard-write; encrypted-media; gyroscope; picture-in-picture; web-share" allowfullscreen></iframe>

**In traditional terms:** this is a REPL, a human at an interactive session.
You run a command, read the result, decide the next command. No scheduler, no
daemon, no shared state between runs, because you are the control loop.

The agent gathers context, acts, and checks its own work inside one turn,
then hands it back. You read it, decide what is missing, and write the next
prompt. No observers get registered. Nothing runs later on its own. The loop
runs in your head, one exchange at a time.

The composability is still there. Any worker function the harness allows
(filesystem, git, database, HTTP) is callable inside the turn without
extra setup. You control when to continue and when to stop.

Technically, this is the simplest case there is: no observers, no
evaluator, no schedule, no list. The task ends the same way
it started, inside a single turn, because a human is the only checkpoint the
work needs.

Use this when requirements are still forming, when every output changes what
you would ask for next. Automating the "what's next" question here is
premature. You do not know it yet either. If you find yourself refining the
same prompt structure repeatedly, you are prototyping a worker function.
Eventually, this prompt can be extracted and registered as a permanent
function.

```text
Use iii and Harness to investigate the following task:

[Describe the feature, bug, or idea.]

Work inside one turn:

1. Inspect the repository and gather the relevant context.
2. Explain the current behavior and identify ambiguities.
3. Propose the smallest sensible implementation.
4. If the requirements are sufficiently clear, implement it and run focused verification.
5. Review your own changes for regressions, security issues, and unnecessary complexity.

Do not invent requirements or begin a recurring workflow. Stop when you either:
- have a verified implementation, or
- need a product/technical decision from me.

End with:
- what you learned,
- what you changed,
- verification performed,
- unresolved questions,
- the best next prompt for me to send.
```

## 2. Goal-based: the check moves off you

**Starts with:** a task with success criteria.

**Ends when:** an evaluator function says to.

Here is the goal-based loop running end to end:

<iframe src="https://www.youtube-nocookie.com/embed/XczdpAZ8_-c" title="Implementing a Goal-Based Agentic Loop in iii" allow="accelerometer; autoplay; clipboard-write; encrypted-media; gyroscope; picture-in-picture; web-share" allowfullscreen></iframe>

**In traditional terms:** this is a retry-until-valid control loop. Do work,
run a validator, and either accept the result or feed the failure back and
try again, up to a budget. Every CI pipeline that retries a flaky step, every
job that re-runs until a health check passes, is this pattern. The validator
is a function, the attempt counter is shared state, and the loop is the
retry.

Here a real observer appears. Say the goal is a Lighthouse score of 90 on a
webpage, five attempts allowed. Instead of you reading the result and
deciding, you put a validator on the worker session's **post-turn hook**
(`harness::hook::on-post-turn`). Each time the LLM's turn ends, the harness
runs the validator before it accepts the result.
The validator checks the result against the stated criteria and either
passes it or denies it. Together with the agent that set up the loop, that
gives three outcomes: **pass, continue, or abort.**

A deny is a *continue*: the harness re-prompts the same session with what the
failed check found, and the agent tries again. A pass accepts the result, and
the validator writes it to state. "**State**" in this case is iii's scoped
key-value store that workers can read and write to. The harness caps the
re-prompts at the turn's `max_validation_retries`. When they run out, the
turn ends as failed, and the reason is recorded.

Some criteria need judgment that a deterministic check can't give, like
whether a cited finding is real. For those, the agent that set up the loop
observes the state key where the passed result lands. When the write lands,
that agent is notified, reviews the result, and decides: pass, continue by spawning
another attempt into the same session with its feedback, or abort. An attempt
counter in state caps how many attempts it starts, so the loop cannot outrun
what you allowed.

The mechanics are a few function calls and some state keys.
`harness::observe` puts the validator on the post-turn hook and observes the
result key. `harness::spawn` starts each attempt. The attempt counter
and the terminal verdict sit in state. The stored state survives restarts, so
a long-running goal loop does not lose its place.

You write the criteria once. The engine runs the exchange between trying and
checking as many times as the budget allows, without you reading a single
intermediate attempt.

Use this when the outcome is measurable and the path to it is not worth your
attention. The evaluator you write here is the first iteration of a logic
gate. When the criteria stabilize, you can extract this evaluator into a
standalone validation function in a worker, turning the loop into a fixed,
automated worker.

```text
Run a goal-based Harness workflow.

Goal: produce a committed security audit of https://github.com/iii-hq/templates at reports/security/<YYYY-MM-DD>.md that:
  1. Enumerates every scan performed, with raw outputs saved under reports/security/<date>/raw/:
       - secrets / high-entropy strings across the full tree and git history,
       - dependency advisories per template (npm/pip/cargo/go as applicable, using each template's own lockfiles),
       - GitHub Actions review (permissions, pull_request_target usage, unpinned actions, ${{ }} injection in run blocks),
       - Dockerfile / container review (unpinned base images, root user, curl|sh patterns, ADD from URLs),
       - insecure defaults each template ships to downstream users (open CORS, disabled auth, wildcard IAM, debug modes, committed .env).
  2. Classifies every finding as Critical / High / Medium / Low / Info with file, line, and one-sentence rationale.
  3. For every Critical and High, includes a minimal proposed patch as a unified diff in the report (do NOT apply, do NOT open PRs).
  4. Contains no unverified severity claim — every High/Critical must cite the exact evidence in raw/.
  5. Ends with a summary table: {template, criticals, highs, mediums, lows}.

Repo: clone https://github.com/iii-hq/templates into a scratch dir under .tmp/audit/.
Budget: 5 attempts.
Constraints:
  - No writes outside reports/security/ and .tmp/.
  - No network beyond git clone and package-registry advisory lookups.
  - No secret exfiltration — findings quote at most 8 chars of any suspected secret.
  - Do NOT push, PR, or merge anything.

Wire it as a validated loop, not a chat sequence. You are the orchestrator: you never write the report yourself.

1. Use the worker session id "<your session id>-sec-audit" (a validator can only scope to children under your session id). Use the state scope "sec-audit-<date>" and write 0 to its "attempts" key.

2. BEFORE the first spawn, gate every worker turn with a structural validator via @fn(harness::observe):
   - function_id: "harness::hook::on-post-turn"
   - target: { function_id: "fp::pipe" } (fetch @fn(engine::functions::info) for fp::pipe and harness::hook::on-post-turn first: the pipe steps and the hook args are in their schemas; your own allow list must include every function the pipe calls)
   - args.sessions: ["<worker session id>"]
   - args.payload: { through: [
       { function: "state::get", payload: { scope: "<scope>", key: "summary" } },
       { function: "fp::get", payload: { path: "/scans" } },
       { function: "fp::size" },
       { function: "fp::when", payload: { op: "==", to: 5 } },
       { function: "state::set", payload: { scope: "<scope>", key: "submitted" } } ] }
     A failing fp::when stops the pipe and denies the turn, so "submitted" is written only once all five scans are recorded.
   - args.result_into: "/value"
   - args.retry_prompt: "VALIDATOR: only {value} of the 5 required scans are recorded in the summary. Finish the missing scans, update the report and the summary, and do not restart the audit."
   - args.timeout_ms: 30000
   A deny re-prompts the worker in the same session, up to its max_validation_retries.

3. Observe the validated result via @fn(harness::observe), with no target, so it notifies you:
   - function_id: "state::on-changed", filtered on input.scope = "<scope>" and input.key = "submitted"
   - lifecycle.expires_in_ms: how long one attempt should take (e.g. 3600000)

4. THEN @fn(harness::spawn) the worker into "<worker session id>" with the goal, constraints, repo URL, and the instruction: before you finish, state::set { scope: "<scope>", key: "summary", value: { path, attempt, scans: [one { name, raw_path } per completed scan], counts } }.
   - options.max_validation_retries: 2
   - options.functions.allow: git clone, file read/write scoped to allowed paths, shell for scanners, package-registry lookups, state set.
   End your turn.

5. On each notification, review the submitted report yourself:
   a) confirm the report has all five scan sections, a severity for every finding, a diff under every High/Critical, and the summary table,
   b) spot-check 3 random High/Critical findings by opening the cited file:line and confirming the evidence in raw/,
   c) confirm constraints held (no writes outside allowed paths, no full secrets quoted, no PRs opened),
   d) decide pass / continue / abort:
      - continue and attempts < 5 → increment "attempts", observe again as in step 3, @fn(harness::spawn) the next attempt into the SAME worker session with your feedback, end your turn,
      - pass / abort / attempts exhausted → write { verdict, evidence } to "verdict" in the scope, and @fn(harness::unobserve) the validator.
   If the notification is a deadline notice instead, @fn(state::get) "submitted" first: the validator may have written it while nothing was observing it. If it is not there, count a failed attempt.

Return the worker session id, the validator observer id, the state scope and keys, and how to cancel (harness::stop the worker, unobserve the validator, delete the scope's keys).
```

## 3. Time-based: the start moves off you

**Starts with:** a cron.

**Ends when:** the fixed task finishes, then it waits for the next tick.

Here is the time-based loop running end to end:

<iframe src="https://www.youtube-nocookie.com/embed/gKqS7AVnnvY" title="Implementing a Time-Based Agentic Loop in iii" allow="accelerometer; autoplay; clipboard-write; encrypted-media; gyroscope; picture-in-picture; web-share" allowfullscreen></iframe>

**In traditional terms:** this is a cron job, a scheduled batch worker. A
timer fires, a job runs a fixed task against fresh inputs, and it writes its
output somewhere durable. Nightly reports, hourly syncs, the daily digest.
The only change is that the job body is an agent turn instead of a script.

Sometimes agentic tasks need to run on a schedule. iii has a worker for this
too, the same worker that the rest of the system would use for this same
task: **the cron worker.**

Here a session observes `cron::on-tick`. Every tick notifies that session, and
it spawns a fresh agent session that performs the same fixed task each time:
**check the PR, fix CI, review yesterday's issues.** The task never changes, and it runs the same
each and every day.

Importantly this schedule is not a separate service, it's just another
worker. **Cron is a standard iii worker; you can add it with
`iii call compose::add worker=cron`.** The engine delivers cron ticks the
same way it delivers any other event, so the child session, the state it reads, and the
functions it calls are all part of the same system.

Some time-based loops will add a second. For example in this case it would be
a validation check that makes sure all claims are confirmed before a daily
report goes out. It could be implemented as:

1. A validator on the daily agent's post-turn hook, which runs before its
   turn can end
2. An observer of a state mutation, such as the daily agent writing its draft
3. An observer of its own cron schedule
4. An observer of a function in a worker that you define that works exactly
   as you need for your use case

Once the schedule and task prove reliable, the cron configuration and the
agent turn become a production-grade worker, ready to be deployed as part of
your system.

In iii you get to choose the behavior rather than it being prescribed, or let
the agent make sense of what is best in your use case as it can see and use
all of the same exact functions.

```text
Create a recurring iii workflow that runs every weekday at [TIME AND TIMEZONE]. This session is the scheduler: it never does the daily work itself.

1. Observe the schedule via @fn(harness::observe), with no target, so each tick notifies this session:
   - function_id: "cron::on-tick" with args { expression: the cron spec } (fetch @fn(engine::functions::info) for cron::on-tick before registering: its args_format is the schema)
   - once: false, so this one observer notifies you on every tick.

2. On each tick:
   a) Overlap guard: if the state key "<date>/lock" in the scope "daily-reports" exists, end your turn. Otherwise set it.
   b) Create a one-shot observer via @fn(harness::observe) on "state::on-changed", filtered on input.scope = "daily-reports" and input.key = "<date>/draft", with lifecycle.expires_in_ms set to how long the daily run should take.
   c) @fn(harness::spawn) the daily agent into "<this session id>-daily-<date>":
      - task: inspect [<add your repo here>], review open PRs and CI, fix deterministic branch-caused failures, run focused verification, write (do not publish) a concise report to "<date>/draft" in the scope "daily-reports".
      - options.functions.allow: read/edit/verify/state::set — NOT the publish function.
   d) End your turn.

3. When the draft notification arrives, @fn(harness::spawn) a publish-gate reviewer into "<this session id>-review-<date>":
   - task: read the draft from state, check it against publish rules (no secrets, no speculative changes, cites verification, non-empty when claiming action), and only then call the publish function. If it rejects, write the reasons to "<date>/rejected" in the same scope and skip publishing that day.
   - options.functions.allow: state::get, state::set, and the publish function only.
   If the deadline notice arrives instead, write that the daily run missed its window to "<date>/missed" in the same scope, and do not publish.

Return the schedule observer id, the state key layout, and how to disable it (@fn(harness::unobserve) the schedule observer).
```

## 4. Proactive: neither question is yours

**Starts with:** an event, with nobody watching.

**Ends when:** an agentic reviewer approves.

Here is the proactive loop running end to end:

<iframe src="https://www.youtube-nocookie.com/embed/XYuRQbJTzXc" title="Implementing a Proactive Agentic Loop with iii" allow="accelerometer; autoplay; clipboard-write; encrypted-media; gyroscope; picture-in-picture; web-share" allowfullscreen></iframe>

**In traditional terms:** this is an event-driven pipeline. An event lands on
a queue, a consumer picks it up, work flows through stages that pass state
between them, and a review gate approves or rejects before anything ships.
Queue, workers, shared state, a validation stage: a saga with a compensating
reviewer. Every production system that processes incoming events through a
fan-out and a check is built this way. Agents in iii are the same.

This loop hands off both questions (when to start and when to finish), and
adds a piece the other three do not need: something whose only job is to say
no. An event, a new issue, a failed check, a support message, starts a small
workflow with three stages. A triage step classifies what came in and decides
whether it deserves work. A second agent, in its own session, does the work
and writes its output to state instead of acting on it directly.

A third agent reads the result once the second agent writes it to state.
This reviewer reads the original event, the criteria triage set, and the
drafted output, then returns approve, revise, or escalate.

The composition is where iii's one primitive pays off. A **cron writes new events
to state**. An observer of `state::on-changed` picks them up and notifies the
session that runs the pipeline, which starts triage. A validator on the
analysis session's **post-turn hook** makes sure a draft exists before that
turn can end, and the draft landing in state starts the reviewer. Three
sources, one engine, one registry. Everything runs completely autonomously.

Approve publishes the result. Revise sends it back with concrete feedback,
capped at a couple of retries. Escalate stops the loop and hands the case to
a person. No stage grades its own work. The step that produces the answer is
never the step that decides if the answer is good enough.

Use this for standing responsibilities, the kind where you cannot predict
what is coming in, only that something reliably will. The pipeline of intake,
analysis, and adversarial review is a blueprint. As triage and review
standards solidify, you can formalize these stages into distinct workers in
iii, creating permanent, autonomous workers that operate without manual
oversight.

Moreso, the proactive loop in iii is not a fixed architecture. If you need to
add adversarial checks, insert human gates, or shift the boundaries of your
scope, you just modify the logic. You aren't fighting against a rigid
framework or learning a proprietary hook system that lives outside your
stack. Every change you make still uses the same one primitive:
**functions you call and observe.**

```text
Set up a proactive workflow for new issues opened on https://github.com/iii-hq/templates that produces a triage response comment, adversarially validated before it posts.

This session is the dispatcher. It never classifies, analyzes, or reviews an issue itself: each stage is a sub-agent it spawns when the previous stage writes to state. Verify shapes live via @fn(engine::functions::list) / @fn(engine::functions::info).

State layout, two scopes:
  - "templates-pipeline": the stage hand-offs, keys <number>/incoming, <number>/criteria, <number>/response_draft, <number>/verdict. Every write here notifies you.
  - "templates-issues": your own bookkeeping, keys <number>/seen, <number>/status, <number>/revisions. Nothing observes it, so your own writes never notify you.

1. POLLER — @fn(harness::observe) "cron::on-tick" every 10 min, with no target and once: false. On each tick:
   - list open issues on iii-hq/templates, skipping any the bot account opened,
   - for each issue with no templates-issues <number>/seen, write { number, title, body, labels, author, created_at } to templates-pipeline <number>/incoming and set <number>/seen.

2. STAGE OBSERVER — @fn(harness::observe) "state::on-changed", with no target and once: false, filtered on input.scope = "templates-pipeline". Each write notifies this session, and the key's last segment says which stage runs next.

3. On <number>/incoming → TRIAGE: @fn(harness::spawn) "<this session id>-triage-<number>" with the issue payload.
   - task: triage agent that
       a) reads the issue body + labels,
       b) classifies as bug / feature-request / question / docs / security / duplicate / spam / needs-info,
       c) if not spam or duplicate, writes the classification and acceptance criteria to templates-pipeline <number>/criteria covering: which template(s) are affected, minimal repro attempted, existing docs/issues cross-referenced, response cites file:line where relevant, no speculative fixes claimed as verified,
       d) if spam or duplicate, writes templates-issues <number>/status = "no-action" instead.
   - options.functions.allow: github read, state get/set. NO github write, NO code edit.
   Write templates-issues <number>/status = "triaging".

4. On <number>/criteria → ANALYSIS:
   a) FIRST gate the analysis session via @fn(harness::observe):
      - function_id: "harness::hook::on-post-turn", target: { function_id: "fp::pipe" }
      - args.sessions: ["<this session id>-analysis-<number>"]
      - args.payload: { through: [
          { function: "state::get", payload: { scope: "templates-pipeline", key: "<number>/response_draft" } },
          { function: "fp::when", payload: { op: "not_empty" } } ] }
      - args.retry_prompt: "VALIDATOR: no draft yet. Write your response to templates-pipeline <number>/response_draft before you finish."
      - args.timeout_ms: 30000
      A failing fp::when denies the turn, so the analysis turn cannot end without a draft.
   b) THEN @fn(harness::spawn) "<this session id>-analysis-<number>" with the issue payload + criteria. It owns:
      - github read (issues, PRs, commits),
      - git read on the templates repo,
      - shell read-only for reproducing (scoped under .tmp/issue-<number>/),
      - state set to write the drafted response to templates-pipeline <number>/response_draft with { classification, summary, repro_result, root_cause_hypothesis, next_steps, cited_files[], suggested_labels[] }.
      - Must NOT self-post to GitHub; must NOT declare resolved; must cite file+line for any code claim; must state explicitly when it could not reproduce.
   c) Write templates-issues <number>/status = "analyzing".

5. On <number>/response_draft → REVIEW: @fn(harness::spawn) "<this session id>-review-<number>-<revision>".
   - task: adversarial reviewer that
       a) reads the issue, criteria, and response_draft,
       b) spot-checks any file:line citation by opening the referenced file at HEAD,
       c) rejects: speculative root cause without evidence, "should work" claims without repro, unrequested scope, tone problems, or suggestions that violate template constraints,
       d) on approve, posts the response as an issue comment on iii-hq/templates and applies suggested_labels via github API,
       e) writes { verdict: "approve" | "revise" | "escalate", reasons, comment_url? } to templates-pipeline <number>/verdict.
   - options.functions.allow: github read + comment-post + label-apply only (no close, no assign to humans, no edit-others-comments), state get/set.

6. On <number>/verdict:
   - approve → write templates-issues <number>/status = "posted" with the comment URL, and @fn(harness::unobserve) the analysis validator,
   - revise (≤ 2, tracked in templates-issues <number>/revisions) → @fn(harness::spawn) another analysis turn into the SAME analysis session with the reviewer's reasons; the validator from step 4 still gates it, and its new draft notifies you for another review,
   - escalate / revisions exhausted → write status = "escalated", route to [HUMAN/CHANNEL] with all evidence, and unobserve the analysis validator; do NOT post.

Rules:
   - Each stage runs in its own child session with the minimum allow list. End your turn after every dispatch.
   - Your own allow list must include fp::pipe, fp::when, and state::get, because a validator can only call functions you can call.
   - Dedupe on issue number — updates to the issue body do NOT re-enter intake unless a maintainer adds the label `retriage`.
   - Never react to comments the workflow itself posted (filter out the bot account in the poller).
   - A session holds at most 64 live observers: unobserve each analysis validator once its issue settles.
   - Before ending setup, verify via @fn(harness::observers::list) that the poller and the stage observer are live.

Return: poller observer id, stage observer id, the two state scopes and their keys, per-stage allow lists, escalation channel, disable instructions (unobserve poller + stage observer, unobserve any live analysis validators, optionally delete both scopes).
```

## One job at a time

Line up the loop types that we discussed, and you'll see how you move between
them by progressively handing off responsibility from yourself to the agentic
system:

1. Turn-based keeps both the start and the validation with you.
2. Goal-based hands off the validation.
3. Time-based also hands off the start.
4. Proactive hands off both start and validation, and adds a reviewer
   agent.

None of these is "more advanced" than the others. The real question is what
kind of task you're looking at: exploratory, measurable, recurring, or
standing.

## Why this is ordinarily simple on iii and not elsewhere

Let's look back at the software engineering patterns not specific to agents,
such as a retry-until-valid control loop, a cron job, an event-driven
pipeline.

On a regular stack, building the proactive loop alone means standing up a
queue, a state store, a scheduler, retry logic, a review service, and an
observability pipeline, then writing the integration code that holds all of
them together and correlating logs across every boundary when something
breaks. The pattern is proven and has been used in production for decades.
What's new is the *integration cost* for introducing this pattern to a new or
existing system.

On iii there is no integration, because every piece you need to build a
working system is a worker on the same engine. The queue is a worker. Cron is
a worker. State is a worker. The reviewer is a function you register. The
trace crosses all of them because the engine emits the metadata required for
it. That is why each loop above was done as a single prompt and did not
require building a full project from scratch. You are not integrating six
systems to reproduce a distributed pattern, you are only naming functions and
observers on one iii engine that already manages durability, routing,
retries, and state.

This is the difference between iii and a framework that wraps your agent. A
framework gives you a loop primitive and stops at the edge of its own
runtime. The moment you need a real queue or real scheduling or real state,
you are back to integrating outside systems. On iii the queue, the schedule,
and the state are the same kind of thing as the loop, so the pattern never
leaves the engine.

The trending term this month is "loop engineering." The thing underneath it
is distributed systems, and iii is where distributed systems are built for
today's needs.

## Where to start

- Still working on prompts for what to ask? Stay turn-based. Don't build a
  loop for a question you haven't finished asking.
- The first time you can write success criteria as a sentence, try
  goal-based, and keep the budget small.
- The first recurring task you keep forgetting to run yourself, move to
  time-based before anything fancier.
- Only move to proactive loops once you trust the reviewer agent you've
  built. A loop with nobody watching and nothing that can say no is an agent
  nodding along to its own work.

The more of the loop you hand to the system, the less of it you carry in your
head. Pick the structure that matches the task, not the one that sounds the
most automated. Whichever you pick, you are building a familiar
distributed-systems pattern out of one prompt, on an engine that treats the
queue, the schedule, the state, and the agent as the same kind of thing.

If you want to try using iii as a harness for your next or current project,
the install guide is at [iii.dev/docs/install](https://iii.dev/docs/install).
We've also got a Discord where someone is always around to help out:
[discord.gg/iiidev](https://discord.gg/iiidev).

iii is open source. The engine is at
[github.com/iii-hq/iii](https://github.com/iii-hq/iii). The harness workers
are at [github.com/iii-hq/workers](https://github.com/iii-hq/workers). The
worker registry is at [iii.dev/registry](https://iii.dev/registry). The docs
are at [iii.dev/docs](https://iii.dev/docs).

Mike Piccolo, Founder & CEO [@iiidevs](https://x.com/iiidevs)

**P.S.** The iii harness works exactly the same in production. The proactive
prompt above added a queue, shared state, and a review gate the same way a
standing service would. If you wanted to lift that loop out of the harness
and run it as its own orchestration, you would follow the same functions and
observers it already used. **That is the next post,** and it is why loop
engineering and the orchestration you deploy are the same one primitive
all the way down.
