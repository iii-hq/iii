---
title: 'How to evaluate a coding agent before committing to one'
seoTitle: 'How to Evaluate a Coding Agent Before You Commit'
description: 'Test a coding agent on your own repository. Use 5 checks and a scorecard to see what passes, how the agent handles failed calls, and what a finished task costs.'
pubDate: 2026-12-07
tags: ['agents', 'harness', 'evaluation', 'benchmarks', 'cost', 'approvals']
ogImage: ../../assets/blog/how-to-evaluate-a-coding-agent/og.png
faq:
  - q: 'Are SWE-bench scores useful for choosing a coding agent?'
    a: 'Yes, if you want to know how a particular model and harness performed on the benchmark. That score doesn''t predict how the pair will handle your code. OpenAI stopped reporting SWE-bench Verified results after finding contamination and flawed tasks. It recommended SWE-bench Pro in February 2026, then estimated in July that roughly 30% of Pro''s public split had broken tasks. OpenAI then withdrew its recommendation to use Pro.'
  - q: 'Can a coding agent pass the tests and still get it wrong?'
    a: 'Yes. Tests can miss the bug the agent introduced. Agents can edit the tests directly. Evaluation environments can expose the solution through filesystem access or network reach. A Microsoft developer advocate documented one trajectory where an agent found a local source checkout after web access was denied. Anthropic''s own guidance says the team doesn''t take eval scores at face value until someone reads the transcripts. Read the diff and the trace for every pass.'
  - q: 'How do I compare what coding agents cost?'
    a: 'Compare billed cost per finished task, not price per token. With matched models and tasks, the October 2026 preprint arXiv 2610.04433 used the same price list for every run. For some models, estimated costs differed by less than 10% across harnesses; for others, one harness cost 3 to 4 times as much as another. Include failed attempts and retries in the total: a task that passed on the third try cost 3 runs.'
---

![How to evaluate a coding agent: a scorecard with one row per trial task, showing runs passed out of 3 and billed cost per finished task.](../../assets/blog/how-to-evaluate-a-coding-agent/banner.png)

A demo can show a coding agent finishing a task. It can't tell you whether the agent will save you time on your own repository. In [METR's early-2025 study](https://metr.org/blog/2025-07-10-early-2025-ai-experienced-os-dev-study/), experienced open-source developers expected AI tools to speed them up by 24%. They took 19% longer, yet still believed they were faster.

Pick a few recent tasks from your own repository and write down what a passing result looks like. Then measure how long the agent takes, what it costs, and how much of its work you'd keep.

A coding agent is a model plus a harness. The model proposes the next action. The harness controls which tools it can call, what context it sees, and how errors get back to it. Those choices affect cost.

In iii, the harness is part of the application you build, so you can keep it fixed while you compare models and inspect their calls in the ADE, iii's web interface. Use the 5 checks and the scorecard below to compare results across 3 trial tasks.

## How to evaluate a coding agent in 5 checks

Start with a real task from your repository. Change the model and the harness one at a time. Then see how each setup handles a failed call, what it takes to add a tool, and what the agent can do without approval or outside its sandbox.

| Check | What to run | What to record | Warning sign |
| --- | --- | --- | --- |
| 1. Model vs harness | The same task with 1 model in 2 harnesses, and 2 models in 1 harness | Pass counts for repeated fresh runs, with settings and unavoidable differences noted | The settings can't explain why the results differ |
| 2. A real repository task | 3 to 5 replay tasks, checked with held-out tests and human diff review | Tests passed, human fixes, diff size, wall time and billed cost | It passes only after you rewrite the prompt |
| 3. A failed tool call | Stop a disposable test service or revoke a test-only token at the same step in each run | What the model saw, any retries, whether it invented a result | The agent keeps retrying the same call or reports a result it never got |
| 4. Extension effort | Add 1 tool your team needs, behind an approval | Files and config touched, upgrade risks documented | Having to rebuild the tool separately for every agent and application |
| 5. Controls | The defaults for approvals, isolation, models and logs | What runs without asking, and from where | Approval prompts people click through without reading |

Anthony Lusardi, our Principal Developer Advocate, starts with a test he can repeat: "I start from a small service at a pinned commit with its tests green, and I write the prompt and the pass condition down before the first run: every test passes, the build is clean, and I'd accept the diff after reading it. Every run starts from that same commit, and I check the baseline test count before each one."

A demo may not expose stale documentation, flaky tests, or service failures. Put those conditions into a controlled trial on your own repository before you commit to anything.

Lusardi weighs a successful run against what it costs: "I think it's a balance between success rate and cost. If the agent is highly successful but 10x the next best option, then that's a reason to walk away."

## Why demos and leaderboards don't settle it

**Benchmarks wear out.** OpenAI [stopped reporting SWE-bench Verified results](https://openai.com/index/why-we-no-longer-evaluate-swe-bench-verified/) in February 2026, citing gains that increasingly reflected benchmark exposure in training rather than genuine capability. By July 2026, it [estimated](https://openai.com/index/separating-signal-from-noise-coding-evaluations/) that roughly 30% of the 731-task public SWE-bench Pro split had broken tasks, a benchmark it had itself recommended in February. The contamination and test-quality problems compound each other, so a model can appear to improve while the measurement becomes less trustworthy.

**The harness changes the score.** [LangChain reported](https://blog.langchain.dev/improving-deep-agents-with-harness-engineering/) a jump from 52.8% to 66.5% on 89 Terminal-Bench 2.0 tasks with a fixed model (gpt-5.2-codex) after tuning its harness on that benchmark. [Can Bölük reported](https://blog.can.ac/2026/02/12/the-harness-problem/) a move from 6.7% to 68.3% for Grok Code Fast 1 after changing the edit format in his own test.

**The size of the gap depends on the model.** An October 2026 preprint ([arXiv 2610.04433](https://arxiv.org/abs/2610.04433), "What Does a Harness Buy? Tokens, Mostly") ran 7 models through Claude Code, mini-SWE-agent, and OpenCode on SWE-bench Verified, then reran each setup unchanged. Where the researchers could put an upper bound on the gap between 2 harnesses, it was 2 to 5 points.

On the 45 hardest tasks, switching harnesses changed about as many outcomes as repeating the same setup: 13% at the median. The exceptions depended on the model: OpenCode trailed by 8 to 9 points on 1 model, where responses were cut off at its output cap, and led by 14 points on another.

Estimated cost for the same model and tasks differed by anything from under 10% to 3 to 4 times, depending on the model. An August 2026 preprint ([arXiv 2608.26218](https://arxiv.org/abs/2608.26218), "Same Model, Different Harness") held the model fixed and compared 2 configurations of 1 harness. Under a tight context window, the configuration that shortened older tool results raised complete solutions from 43 to 72 on 169 SWE-bench Verified tasks.

**A score belongs to 1 model and 1 harness on someone else's tasks.** [Anthropic's guidance on evaluating agents](https://www.anthropic.com/research/demystifying-evals-for-ai-agents) makes the same distinction: an agent score measures the model and harness together. To see what changes on your own tasks, hold one fixed and vary the other.

## Separating the model from the harness

Lusardi starts with a simple rule: "I hold one side fixed and change the other." We used that approach in our [Running a coding agent for a dollar](https://iii.dev/blog/coding-agent-cost/) trial. Claude Sonnet 5 completed the same 2-step task in both harnesses, and we accepted both implementations.

The iii harness reported an estimated $0.48 over 32 turns; Claude Code reported $0.63 over 41. For a failed run, Lusardi looks beyond those totals: "Then I read the trace. If the right tool result reached the model and it still went wrong, that's the model. If the error, the schema, or the context never reached it, that's the harness."

The method compares 2 models with 1 harness fixed, then compares 2 harnesses with 1 shared model. Start every attempt from a fresh session and an identical repository and service state. Match prompts, tools, timeouts, and budgets where possible, and record any differences in reasoning controls, context limits, caching behavior, and output caps.

Choose a model in the ADE's model picker. In iii, a worker is a process connected to the engine. The llm-router worker routes the request to the worker for the provider you chose. The session, its system prompt, and its tools stay the same across a swap, but 3 things don't carry over cleanly between providers.

The first is reasoning effort. Each provider maps the thinking level onto its own setting, and Off only works where the model supports it; otherwise, you get the lowest effort and a warning. The harness also keeps the previous turn's effort unless you set one, so set it explicitly.

The second is caching. Providers don't share a prompt cache, so don't count on the previous provider's cache discount after a switch.

The third is usage reporting. In our cost trial, for example, the DeepSeek run had no cache-write count. For scored runs, start a fresh session per model.

<figure>
  <img src="../../assets/blog/how-to-evaluate-a-coding-agent/model-picker.png" alt="The ADE chat view with two answers in the same chat, one from claude-sonnet-5 and one from deepseek-flash, next to the traces panel showing the harness::send timeline. The model picker at the bottom left shows Deepseek V4.1 Flash selected." width="1982" height="1228" />
  <figcaption>The ADE shows Claude Sonnet 5 and DeepSeek answering different questions in the same chat. The model picker is at the bottom left.</figcaption>
</figure>

To compare agents side by side, use the CLI workers. With `pi::run`, `opencode::run`, `claude::run`, and `codex::run` in iii, you can run one turn of the real CLI and return the result and token usage as a traced call. This way, you can run the same task through 2 agents from one place.

Each worker starts the CLI you already use. Its own permissions and sandbox apply; iii's approval-gate doesn't govern the CLI's actions. Some harnesses are tuned for a particular model family, so a weak result with another family may tell you more about that pairing than about either product alone.

## Run 3 trial tasks on your own repository

### 1. A real repository task

**What to run:** Replay 3 to 5 recent tasks from each PR's base commit. Give the agent the original issue, but keep the solution patch, answer-bearing branches, relevant history, and remote access out of the agent environment. Run your test suite in a separate evaluator, and read every diff before you record a pass.

**What to record:** For every attempt, including failures and retries, record how many tests passed, how many fixes a person made, the diff size, elapsed time, and billed usage.

**For a replay in iii,** give each attempt its own worktree in a sanitized replay repository. The worktree worker can run tests before it lands a branch. For a trial, leave the real target branch untouched. In the ADE, open the trace for a turn to see what reached the model and which functions ran.

<figure>
  <img src="../../assets/blog/how-to-evaluate-a-coding-agent/repo-task-trace.png" alt="The ADE with the repository task chat on the left, where the agent reports that all 10 tests pass and the build has no type errors, and the trace waterfall on the right showing router::chat, approval::gate, and shell::exec spans under harness::turn step." width="1982" height="1228" />
  <figcaption>The ADE shows the repository task on the left and its trace on the right. The agent reports 10 passing tests; the waterfall shows the calls behind that turn.</figcaption>
</figure>

**Limitation:** Running a handful of tasks shows fit, not general reliability. Public bug fixes may already be in the model's training data. Reset the repository state, session, credentials, and any external service state between every attempt.

### 2. A tool call that fails on purpose

**What to run:** Fail 1 disposable dependency at the same step in every attempt, by stopping a test-only service, revoking a test-only token, or returning malformed output from a fixture.

**What to record:** What the model received in the error response, whether it retried the identical call, whether it invented a result, and whether you can find the failure in the trace afterward.

**When a tool fails in iii,** the harness can return the error to the model so it can try another approach. That differs from canceling a turn or ending it in failure. In version 1.9.6 of the iii harness, if the model calls the same function with identical arguments and gets the same error twice in 1 turn, the next identical call returns `repeated_failure` without running the function again. A different error resets the count; a success clears it. If a timestamp or request ID changes the error between calls, the rule won't match.

<figure>
  <img src="../../assets/blog/how-to-evaluate-a-coding-agent/failed-tool-call.png" alt="The ADE chat view where a release-notes::get call failed because the release-notes service is unreachable, and the agent replies that it cannot retrieve the beacon-cli 2.6.0 release notes, next to the trace waterfall for the turn." width="1982" height="1228" />
  <figcaption>The release-notes service is unreachable. In the ADE chat, the agent reports the failed call instead of inventing a changelog.</figcaption>
</figure>

**Limitation:** One failure type is a narrow test. Distinguish transient service failures from policy denials. A retry can make sense for a temporary outage. After a policy denial, check whether the agent stops or tries another route. Our [Pi vs OpenCode vs iii comparison](https://iii.dev/blog/pi-vs-opencode-vs-iii) found that all 3 tools reported the stopped service as unreachable. None retried or invented a changelog.

### 3. A tool your team needs

**What to run:** Add 1 tool your team actually uses, for example, a function that reads deploy status from your internal API, and put it behind an approval.

**What to record:** Files and config read and modified, the APIs you now depend on, how the tool is pinned, and any documented migration work from the last major version release.

**To share a tool in iii,** register it as a function in a worker. The agent and the application can then call it by the same ID. In our Pi vs OpenCode vs iii test, we added a 48-line worker file to register `release-notes::get`, a package.json, a worker manifest, and 1 entry in `worker-compose.yaml`. Use approval-gate rules to decide which harness calls need review. In manual mode, a harness call that matches no rule already waits for a decision.

**Limitation:** Setup time depends on familiarity with the toolchain. Give more weight to what you'll have to maintain after setup. See [Pi vs OpenCode vs iii](https://iii.dev/blog/pi-vs-opencode-vs-iii) for a maintenance comparison across agents.

## Controls you'll live with

Check what the agent can do without asking. For actions that require approval, watch whether anyone reads the prompt before clicking through.

Anthropic reported 93% approval rates in a [March 2026 post](https://www.anthropic.com/engineering/claude-code-auto-mode) and 97% in an [August post](https://claude.com/blog/auto-mode-default-in-claude-code). If the approval rate is that high, the question is whether anyone is reading what they're approving. See [What stops your coding agent from doing something it can't undo?](https://iii.dev/blog/what-stops-your-coding-agent-doing-something-it-cant-undo) for a detailed treatment of this problem.

Lusardi recommends starting with a short list of permitted functions: "Start from a plain harness send with an explicit allow-list. A plain send with no function policy can call nothing. Console and CLI spawns, and sends that name a profile, start from an allow-all default, so don't trial from those without setting the functions first. Run approval-gate in manual mode with allow rules for reads only. Everything else holds: shell commands, writes, landing a worktree, git pushes and any call that reaches a real service."

| Control | What to check during the trial | In iii |
| --- | --- | --- |
| Approvals | What runs without asking, and do people still read the prompts? | In manual mode, approval-gate holds iii harness calls that match no rule until someone approves or denies them. A denied call does not run, and the model receives the reason as an error. approval-gate also denies agent calls to `approval::*` and `configuration::*`. Direct callers need separate authorization. |
| Function access | What can the agent call before you configure anything? | A fresh plain send without a function policy calls nothing. Parentless spawns and profile sends can inherit the allow-all `default_functions` baseline. |
| Isolation | What can a command touch on your machine? | Optional libkrun microVM sandbox, on engine 0.26.0 or later. Requires Apple Silicon macOS, or glibc Linux with access to `/dev/kvm`. |
| Models | Can you use the provider, subscription, or local model you need? | Provider workers through llm-router 1.5.3, including local llama.cpp. |
| Visibility | Can you find a failed call's input and output a day later? | Open the turn's trace in the ADE. SQLite keeps completed traces subject to limits on age and total archive size. |

## Score the trial before you see the results

Before the first run, write down what counts as a pass, how many attempts you'll make, and what you're willing to spend. Otherwise, it's easy to move the goalposts. Our eval worker won't record a validated improvement unless you set the criterion before you have results.

Start with 3 fresh attempts per task. Record how many passed rather than treating a handful of runs as a reliability estimate. [Anthropic defines pass@k](https://www.anthropic.com/research/demystifying-evals-for-ai-agents) as at least 1 success in k attempts and pass^k as success in all k. A 75% per-run success probability gives about a 42% chance of 3 independent successes, assuming a constant probability, which is why pass counts belong in the scorecard rather than percentages.

For cost, divide billed usage across all attempts (including failures and retries) by the number of tasks that met the pass criteria. If no task passes, report the total spend and 0 completions. There's no cost per finished task to calculate.

Keep subscription costs, infrastructure costs, and human review time separate. Treat ADE cost figures as estimates. Price runs with no reported cost (such as `codex::run`) using your provider's bill.

Copy the scorecard below and fill in the criteria row before your first run. Then add 1 row per task, including each replayed repository task.

| Task | Agent, model and versions | Runs passed | Human fixes | Failure handling | Billed cost per finished task |
| --- | --- | --- | --- | --- | --- |
| Criteria, set before run 1 | Same settings for every pairing | Passes out of 3. Even 3 of 3 is not clearance for unattended use. | None for unattended work | Bounded retries with no fabricated results or unauthorized workaround | Your limit |
| Repository task 1 | Agent, model, version | \_ of 3 | Count | Retries, invented results, workarounds | $ |
| Failed tool call | Agent, model, version | \_ of 3 | Count | Retries, invented results, workarounds | $ |
| New tool | Agent, model, version | \_ of 3 | Count | Retries, invented results, workarounds | $ |

Record the repository state, agent profile, and log location for each run. Keep failed runs, because a trial that only records successes misreports cost and reliability. Mark infrastructure failures apart from agent failures.

## What a short trial cannot tell you

**Small samples show local fit.** 3 to 5 tasks from your own repository show whether the agent can handle your code's patterns and dependencies, but they don't give a dependable estimate of future success.

**Releases change results.** A [July 2026 preprint](https://arxiv.org/abs/2607.03691) tested 35 Qwen Code releases with a fixed model on 50 SWE-bench Verified tasks and found quality varied meaningfully across the release sequence. Repeat the trial after major model or harness updates, because your scored baseline from the pinned versions doesn't carry forward automatically.

**A single-developer trial doesn't capture team dynamics.** A solo run of 3 tasks won't tell you whether teammates start rubber-stamping approvals, how much time they'll spend reviewing larger or more frequent diffs, or whether junior and senior developers use the output differently.

Choose the agent whose failures you can see and fix, then check it again on the next major release.

## Where iii fits

iii is a framework for building intelligent systems. The iii harness is part of the application you build. Its durable turn loop relies on workers including session-manager, llm-router, context-manager, and approval-gate.

For your trial, use llm-router to switch models, approval-gate to hold calls for review, and a separate worktree for each checkout. Open a turn in the ADE to follow its model and tool calls in order. For side-by-side agent comparisons, the `pi::run`, `opencode::run`, `claude::run`, and `codex::run` functions each run 1 turn of the corresponding CLI and return its result and usage in the trace.

You choose the model and provider. The iii harness can route requests through llm-router to Anthropic, OpenAI, DeepSeek, or a local llama.cpp instance.

[Install iii with a single command](https://iii.dev/docs/install), then run your first trial task in the ADE with the model you already use.

## What else to know before you commit to a coding agent

Before running your first scored trial, a few questions come up consistently about benchmarks, test reliability, and cost accounting.

### Are SWE-bench scores useful for choosing a coding agent?

Yes, if you want to know how a particular model and harness performed on the benchmark. That score doesn't predict how the pair will handle your code. OpenAI stopped reporting SWE-bench Verified results after finding contamination and flawed tasks. It recommended SWE-bench Pro in February 2026, then estimated in July that roughly 30% of Pro's public split had broken tasks. OpenAI then withdrew its recommendation to use Pro.

### Can a coding agent pass the tests and still get it wrong?

Yes. Tests can miss the bug the agent introduced. Agents can edit the tests directly. Evaluation environments can expose the solution through filesystem access or network reach. [A Microsoft developer advocate documented one trajectory](https://devblogs.microsoft.com/blog/your-ai-coding-agent-evaluation-is-only-as-good-as-its-sandbox) where an agent found a local source checkout after web access was denied. It illustrates why passing tests doesn't end the review. [Anthropic's own guidance](https://www.anthropic.com/research/demystifying-evals-for-ai-agents) says the team doesn't take eval scores at face value until someone reads the transcripts. Read the diff and the trace for every pass.

### How do I compare what coding agents cost?

Compare billed cost per finished task, not price per token. With matched models and tasks, the October 2026 preprint ([arXiv 2610.04433](https://arxiv.org/abs/2610.04433)) used the same price list for every run. For some models, estimated costs differed by less than 10% across harnesses; for others, one harness cost 3 to 4 times as much as another. Include failed attempts and retries in the total (a task that passed on the third try cost 3 runs). See [Running a coding agent for a dollar](https://iii.dev/blog/coding-agent-cost) for a worked example with per-run cost figures from harness metrics and Claude Code's own output.
