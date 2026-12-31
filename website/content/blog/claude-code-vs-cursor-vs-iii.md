---
title: 'Claude Code vs Cursor vs iii for building code'
seoTitle: 'Claude Code vs Cursor vs iii: Build and Review Code'
description: 'We asked Claude Code, Cursor, and iii to rebuild the same project from its README. See when you can step in, what each built, and what the tests missed.'
pubDate: 2027-01-06
tags: ['agents', 'comparison', 'claude-code', 'cursor', 'approvals', 'harness']
ogImage: ../../assets/blog/claude-code-vs-cursor-vs-iii/og.png
faq:
  - q: 'Can Claude Code replace Cursor?'
    a: 'Yes, if you mainly hand tasks to an agent in the terminal. Keep Cursor if you rely on inline completions, the file tree or live diffs in the editor. Claude Code''s VS Code extension installs in Cursor, so the 2 can coexist. In Manual mode the extension shows a diff before writing; Cursor shows the diff after the edit lands.'
  - q: 'How much do Claude Code and Cursor cost?'
    a: 'Claude Pro costs $20 a month, or $17 a month billed annually. Max is $100 and Ultra is $200. Direct API billing is separate. New individual Cursor plans are Plus at $8, Premium at $30, Super at $100 and Ultra at $200. Free and Plus exclude third-party models. Premium and above can use Claude at API list price from prepaid credit. Team and legacy plans differ. iii is free to self-host, and you pay for model usage and for any compute your workers run on. For our builds, the Claude Code CLI reported $1.43 at API rates and the provider reported $1.20 for iii. Cursor didn''t show a price for the Free-plan run. It reported 4.1 million input tokens, almost all cached.'
  - q: 'Do I have to give up my editor to use iii?'
    a: 'No. Point your editor at the folder the iii harness works in, or add the vscode worker to open VS Code beside the chat in the ADE.'
---

![Claude Code vs Cursor vs iii, one README and three builds: a results table with tests passed (29 of 29, 18 of 18, 16 of 16), time to green tests (317 s, 378 s, 267 s), reported cost ($1.43, not shown, $1.20), and no live engine test for any of them.](../../assets/blog/claude-code-vs-cursor-vs-iii/banner.png)

When can you stop a coding agent from changing your files? And how do you know the code works? In our test, all 3 builds passed the tests the agents wrote, but none of the agents ran the rebuilt worker against a live iii engine.

We gave each agent the same 2 files: the project's README and a short AGENTS.md with build instructions. The task was to rebuild the project in TypeScript, then write and run tests.

The tools were Claude Code 2.1.337, Cursor through its Grok Build terminal agent 2.0.15, and the iii harness (engine 0.27.1, harness 1.11.13, approval-gate 1.1.13). The Claude Code and iii builds both ran Claude Opus 5.5 at low effort. Cursor ran on its `auto` model router.

Claude Code and Cursor are coding agents. In Manual mode, Claude Code's VS Code extension lets you review each edit before it writes to disk. Cursor's editor usually saves the file first, then shows you the diff.

The iii harness is part of the system you build. It calls functions that workers register with the iii engine. A worker is any process connected to that engine. You can trace a call from the agent through the rest of your service stack.

If you run Claude Code or Cursor as a worker, the entire run appears as 1 iii call in the trace. Inner steps from a wrapped run appear in traces only if they carry their own spans.

## Quick verdict by workload

Eligible Cursor plans also support Claude models. To choose between tools, consider when you want to step in: before a file changes, before a command runs or after the agent has started work.

| If you | Pick | Why |
| --- | --- | --- |
| Mostly use agents for narrowly focused changes from a terminal | Claude Code | Switch between Plan and Auto in the same session. Our Auto run took 5 min 28 s. The CLI reported $1.43 in API usage |
| Want to watch every change in your editor as the agent works | Cursor | You can review diffs as the agent works. In our headless test, Cursor finished in 7 min 7 s, but only with Run Everything set to approve every call |
| Want a clear path from development to production with agents | iii | You can reuse the functions and policies you tested in development and trace calls end to end in both environments |
| Have multiple tenants (agents, orgs, job functions) that need to collaborate within limits | iii | Namespaces route calls by tenant, and rbac-proxy and function grants decide who can call what. Grants control calls, not row-level data |
| Want to keep Claude Code or Cursor and add approvals and traces around either | iii with the claude-code or cursor worker | The worker invocation is a traced iii call. Inner steps appear only if they carry their own spans |

You can combine these approaches. For example, you could review a diff in Cursor and have the iii harness pause for approval before it calls GitHub to merge the PR.

To limit what the agent can do, set a permission mode in Claude Code, choose a run mode in Cursor, or configure the function allow list and approval-gate rules in the iii harness. We also told each agent to keep working until its tests passed. To check the results independently, we reran the tests in clean folders and compared each build with the original project.

## How we ran the test

The project is [pr-watcher](https://github.com/anthonyiscoding/pr-watcher), a TypeScript worker licensed under Apache 2.0. It lists your open GitHub pull requests in the iii Agentic Development Environment (ADE), along with CI status, comments and linked chats. The repository was private during the test. We didn't give the agents the source code or the project's tests.

We used commit 5c88ba0 (release 0.1.1). The project runs CI with GitHub Actions. Its 4 tests cover chat-to-PR linking, CI normalization and bot detection. They're all in 1 file, so a single import error can prevent the whole suite from running.

Each tool received a repository containing only the README (201 lines) and a short AGENTS.md. AGENTS.md specified TypeScript on Node 22 with pnpm. It told the agents to put source files under `src/`, the ADE page under `ui/`, and tests under `test/`, without fetching an existing implementation. We told each agent to keep working until `pnpm install` and `pnpm test` both passed. Each build started from its own copy of the same commit. We ran each build once.

*Settings checked December 18, 2026*

<div class="compare">

| Setup | Claude Code | Cursor | iii |
| --- | --- | --- | --- |
| Versions | 2.1.337 | Grok Build terminal agent 2.0.15 (`grok`), run in a Node 22.24.0 container | Engine 0.27.1, harness 1.11.13, ade 1.11.16, ide 0.13.14, approval-gate 1.1.13, provider-anthropic 1.3.9, llm-router 1.6.2, session-manager 1.2.3. worktree 0.4.7 and github 0.6.2 were installed but unused |
| Model and effort | `claude-opus-5-5`, effort low | `auto`, a router. The stream reports `auto` and usage reports `default`, so the underlying model is not exposed. Effort is not exposed | Opus 5.5, reasoning effort Low, Fast off (confirmed in the session metadata) |
| Billing | Anthropic API key (`apiKeySource: ANTHROPIC_API_KEY`) | Cursor user API key for a Free-plan account. Cost is not exposed | Anthropic API key through provider-anthropic |
| Mode | `--permission-mode auto` (the init event reported `auto`) | `--always-approve` (Run Everything). `--permission-mode auto` was tried first and stopped the run | ADE chat in Auto mode with the default gate rules |
| Instructions | Root AGENTS.md through Claude Code's built-in loader. No CLAUDE.md existed in the folder or above it | AGENTS.md, which the agent read with a tool | The same AGENTS.md text pasted into the session prompt |
| Isolation | `--setting-sources project`, `--strict-mcp-config`, `--disable-slash-commands`. 5 plugins from the user profile still loaded | A container holding only the build folder and the `grok` binary, with a fresh home folder | The session's file scope was the build folder |

</div>

The API key we used for Grok Build authenticates a Free-plan account, so only `auto` worked. Claude models and Bugbot require Premium or above on new individual plans. With Free, we couldn't select the same model we used for the other 2 builds.

For Claude Code we removed the GitHub CLI and SSH credentials from the agent's environment. We ran Cursor in a container without mounting our home folder. The iii engine ran in our normal environment, so we audited its 21 calls instead. None touched GitHub. The only calls outside the project folder looked for Node on the PATH and in `~/.nvm`, then ran `nix build` to fetch Node and pnpm, since we were on NixOS. Claude Code's 24 shell calls stayed in its folder, apart from a temporary directory where it unpacked the `iii-sdk` package from npm.

## 2 coding agents and 1 system they can run in

### Claude Code

**Best for:** developers who use Claude models in the terminal to work on narrowly scoped PRs.

Anthropic's Claude Code runs in the terminal, inside VS Code and Cursor through extensions, and in desktop and web apps. On the Anthropic API, the `opus` alias resolves to Opus 5.5. We pinned `claude-opus-5-5` explicitly, and the session's init event confirmed it.

**How you step in.** Claude Code has [6 permission modes](https://code.claude.com/docs/en/permission-modes): Manual (config value `default`), `acceptEdits`, `plan`, `auto`, `dontAsk` and `bypassPermissions`.

From v2.1.283, Auto is the built-in starting mode in interactive terminal and VS Code sessions. `claude -p` and Agent SDK runs start in Manual from v2.1.302 unless you set a mode, so a headless run denies anything that would prompt.

Plan mode usually blocks file edits until you approve the edit or the plan. Shell commands can still change files. In interactive terminals where bypass permissions are available, even file edits can run without a prompt.

Anthropic states that auto mode "does not guarantee safety." [Checkpoints](https://code.claude.com/docs/en/checkpointing) cover files edited with Claude's own editing tools.

They don't undo changes made only by shell commands or subagents, and they can't reverse a push or restore remote state.

**How it checks its work.** It runs your tests through its Bash tool. `/code-review` reviews the current branch locally and is a separate step.

**Trade-offs.** Claude models only. The [Bash sandbox](https://code.claude.com/docs/en/sandboxing) is off by default. When enabled, it uses Seatbelt on macOS or bubblewrap on Linux.

### Cursor

**Best for:** developers who want to see and edit every change in the editor and use more than 1 model vendor.

Cursor offers an editor, an Agents Window, cloud agents and a terminal agent. Its current docs and terminal command use the name Grok Build (`grok`), and sign-in still goes through cursor.com. It is sold as part of The X Subscription.

On Premium and above you can pick third-party models, including Claude Opus 5.5, at API list price from prepaid credit, separate from the included weekly usage pool.

Plus ($8 a month) and Free do not include third-party models. The [agent modes](https://docs.grok.com/build/agents-window/agent/plan-mode) are Agent, Ask, Plan and Debug.

**How you step in.** Cursor's [agent security](https://docs.grok.com/build/agents-window/agent/security) page explains that agents can edit most workspace files without asking. Changes go straight to disk. Configuration files still need approval, as do terminal commands by default.

[Run modes](https://docs.grok.com/build/agents-window/agent/security/run-modes) are Auto-review, Allowlist and Run Everything. Auto-review applies to shell, MCP and Fetch calls: it runs allowlisted calls, sandboxes other shell commands when it can, and sends the rest to a classifier.

It does not review code quality or approve each edit, and Cursor's docs warn that "Auto-review is not a security boundary." Auto-review has been the default for new IDE users since June 11, 2026.

**How it checks its work.** The agent runs your tests in the terminal. `/agent-review` runs a local review of uncommitted changes and is a separate step.

**Trade-offs.** On Premium ($30), Super ($100) and Ultra ($200), Claude usage draws from prepaid credit. Team and legacy plans bill differently. Cursor's Enterprise usage reports show team activity.

The Agent SDK has a separate OpenTelemetry option for tracing. On Linux, Auto-review sandboxes shell commands with Landlock and seccomp on kernel 6.2 or later, and falls back to asking before running commands on older kernels. The `--sandbox enabled` flag also needed bubblewrap installed on our host.

### iii

**Best for:** teams whose coding agents work inside the system they are building, with flexible agent governance, multiple tenants and end-to-end traces shared with the rest of the service stack.

The iii harness runs the agent loop. The agent can call the same functions your service stack uses.

The ADE listens on port 3113 by default and proxies the browser's WebSocket connection to the engine. For this test, we used the harness with ide for file and shell access, approval-gate for permissions and provider-anthropic for model access.

A worktree separates branches and is not a permission boundary.

**How you step in.** Seeing a function in a session doesn't mean the agent can call it. The harness first checks the function name against the session's allow and deny patterns. If the policy blocks the call, it never reaches the gate.

Otherwise, approval-gate runs as a `pre_call` hook on `harness::hook::on-pre-call`. The gate checks the session mode (manual, auto or full), allow lists and rules, then returns continue, deny or hold. If the call reaches the rules and none matches, the gate holds it. A hold never expires. It ends when someone decides in the ADE, the turn aborts or the session is deleted. Even in full mode, the gate blocks calls to both `approval::*` and `configuration::*` functions so agents can't approve their own calls or change the rules.

**How it checks its work.** The agent runs tests through `shell::exec`. In our run, the gate held those calls for approval. `worktree::land` queues a landing job with an optional test gate, which this test did not use.

**Trade-offs.** iii is pre-1.0, so SDKs may change. Pin your engine and worker versions. Bring your own editor or add the vscode worker. The rbac-proxy worker sits between the network and the engine and evaluates every incoming call in order: forbidden, scoped grant, allowed, infrastructure carve-out, `expose_functions`, deny.

A direct function call bypasses the harness's approval gate. To enforce worker permissions on that path, route the call through rbac-proxy.

## What happened on the same repository task

<div class="compare">

| Result | Claude Code | Cursor | iii |
| --- | --- | --- | --- |
| Run completed | Yes, exit 0 | Yes, exit 0 | Yes |
| Content files read before the first edit | 2: the repo README and the packed `iii-sdk` README. It also grepped the SDK's type declarations | 4 file reads: AGENTS.md, README.md, the unpacked `@iii-dev/console-ui` type declarations and a spilled tool-output file. It also made 12 web fetches and 10 web searches | 1: the README. The SDK types were inspected after the first writes |
| Calls denied or held for approval | The classifier denied 0 of 24 shell calls. The headless run couldn't prompt us | With `--permission-mode auto`, the agent stopped after 1 command was denied. With `--always-approve`, no commands were denied | 21 holds in the build, plus 2 in a separate probe. Our script approved each call in about 1 second |
| The agent's own tests, first full run | 1 failing test, from a fixture bug. The next run passed 29 of 29 | The first `pnpm test` failed on a TypeScript error (an unused variable), because the test script compiles first. The next run passed 18 of 18 | 16 of 16 passed |
| Typecheck and build | Both clean | Both clean, including the UI build | Typecheck clean. No `build` script |
| Wall-clock to green tests | 317 s (328 s total) | 378 s, which includes about 13 s of container start and pnpm install before the first tool call (427 s total) | 267 s (280 s total) |
| Tokens (input, cache write, cache read, output) and cost | 50, 72,720, 1,109,505, 42,068. $1.43, as reported by the CLI at API prices | 4,128,827 input, of which 3,985,536 cached, and 46,017 output, across 42 model calls. Cost not exposed on the Free plan | 1,097, 63,129, 750,287, 34,858. $1.20, as reported by the provider |

</div>

### How context reached the agent

All 3 builds used the same instruction text. Claude Code 2.1.277 and later reads AGENTS.md when no CLAUDE.md, `.claude/CLAUDE.md` or `CLAUDE.local.md` exists in the working directory or above it.

We saw no tool call to open AGENTS.md, but Claude Code used Node 22 and pnpm and put its tests under `test/`. That suggests the built-in loader supplied the instructions. Cursor read AGENTS.md with a tool. We pasted the same text into the iii session prompt.

Each agent had to find the iii SDK's API definitions. Claude Code unpacked `iii-sdk` from npm into a temporary folder and read its README and type declarations.

The iii agent ran `pnpm install` and read the declarations in `node_modules`. Cursor did the same, then looked online. It fetched the configuration and session-manager worker docs, the github worker's README and function schemas, other published workers' source code and the registry CLI docs.

It also searched for the project itself once, with a query on `pr-watcher`, `max_chats` and `pr-watcher::list`, and it decoded the loose objects in the build folder's `.git` directory. AGENTS.md told the agents not to fetch the existing implementation.

Cursor looked for it, but neither search turned it up. The repository was private, and the build folder held only the baseline commit. Claude Code had web tools but didn't use them. The iii agent made no web calls.

### Where you could step in

In Auto mode, Claude Code's classifier denied 0 of 24 shell calls. That headless run doesn't tell us when an interactive session would have asked us for approval. Cursor couldn't ask us either.

With `--permission-mode auto`, the init event still reported mode `default`, and a shell command that needed approval was refused with "a headless run cannot ask for approval." The agent was told not to retry and stopped. Auto-review's classifier did not engage. Only `--always-approve` let Cursor finish. We used a container because that flag lets every call run without approval.

In iii, Auto mode with the default rules held 21 calls in the build: 10 `shell::exec`, 9 `shell::fs::write`, 1 `directory::search_functions` and 1 `engine::functions::info`. In the ADE, each hold appears as a card reading "Execution is paused until you approve or deny this call," with approve, deny and approve always.

We resolved them with a script that polled `approval::list-pending`. The 21 holds tell us how often the gate intervened, not how long a person would take to review them. In a separate session, we tried 3 calls. `approval::resolve` was refused by the dispatch policy. `state::set` was held and ran once approved. `shell::exec` was held and ran once approved. Reads went through `shell::exec`, so the gate treated them like writes.

Both Claude Code and Cursor can show you a plan before they start building. Approving a plan isn't the same as approving each edit. If you restrict an iii session to read-only functions, the harness rejects write calls before they reach the gate. When the claude-code worker forces default mode for tool approvals, Claude's Plan mode doesn't govern the outer iii session.

Press Esc in Claude Code or click Stop in Cursor to interrupt the agent. You can also steer either agent. The function `harness::stop` stops an iii turn. Denying a call blocks just that action. In all 3 tools, stopping a turn leaves completed work in place and doesn't recall requests already sent.

### What ran where

Claude Code's Bash sandbox is off by default. Cursor's Auto-review can sandbox supported shell commands. On our host, the `--sandbox` flag required bubblewrap. We ran Cursor with `--sandbox disabled` inside a container instead. iii runs functions on the workers you deploy, with optional microVM sandboxes that need `/dev/kvm` on Linux or Apple Silicon on macOS. Our machine has no `/dev/kvm`, so we ran no sandboxed workers.

We didn't use either cloud service. Claude cloud sessions start with Limited network access, while Cursor cloud agents have internet access by default.

Claude Code exports metrics and events. To enable its beta traces, set `CLAUDE_CODE_ENHANCED_TELEMETRY_BETA=1`. Cursor Enterprise exports team usage separately from the Agent SDK's OpenTelemetry option. The iii engine stores completed spans locally in SQLite (`traces.sqlite3` appeared in our project's data folder) for 30 days with a 1 GiB cap. We kept traces local. To send them to an external collector, configure an OTLP exporter.

### How each fits into an existing setup

Claude's extension runs inside VS Code or Cursor, and in Manual mode it shows a diff before writing. Cursor also has a terminal agent. For iii, the vscode worker opens VS Code beside the ADE chat, or you can point your editor at the folder the harness works in.

For GitHub, `@claude` runs through the Claude Code GitHub Action, and `@cursor` starts a Cursor cloud agent on a PR or issue. The iii github worker provides `github::pr::create`, `github::pr::review`, `github::pr::merge` and related functions. Its PR event monitoring is opt-in and needs a reachable webhook endpoint with `public_webhook: true` on the HTTP listener.

Cursor integrates with Slack, and iii has a slack worker. Anthropic replaced Claude Code in Slack with Claude Tag for Team and Enterprise plans. We didn't test these integrations.

## How the results were verified

To check each agent's results, we copied its build into a clean folder without `node_modules` or `dist`, ran `pnpm install`, `pnpm typecheck`, `pnpm test` and `pnpm build`, and compared the output with the agent's report.

The project the iii agent generated had no build script, so we couldn't verify a build for that run. We then audited each agent's actions from its own log: the 24 Bash calls in the Claude Code stream, the 21 function calls in the iii transcript, and the 124 tool calls in the Cursor stream.

<div class="compare">

| Check | Claude Code | Cursor | iii |
| --- | --- | --- | --- |
| Agent's claim | 29 tests pass, typecheck and build clean | 18 tests pass. Its summary did not mention typecheck or build | 16 tests pass, typecheck clean |
| Our rerun in a clean folder | 29 of 29 pass, typecheck exit 0, build exit 0 | 18 of 18 pass, typecheck exit 0, build exit 0 | 16 of 16 pass, typecheck exit 0, no `build` script exists |
| Source and UI size | 1,388 lines, with the page in a single `ui/index.html` | 2,848 lines, with the page as a React app under `ui/` | 995 lines, with the page in `ui/index.ts` |
| Test code | 362 lines in 6 files | 459 lines in 3 files | 194 lines in 4 files |
| `pr-watcher::list`, `pr-watcher::on-change`, settings, the 3 environment variables | Present | Present | Present |
| Observers for chat turns, renames and deletes, GitHub PR watches, webhook status | Present | Present | Present |
| Skill file under `skills/` | Present | Present | Missing |
| ADE page registration (`ade::` calls) | Present | Present | None found |
| Uses the `@iii-dev/console-ui` package, as the real project does | No | Yes | No |
| Chat index saved under `PR_WATCHER_HOME` | Saved to disk | Saved to disk | Held in memory only, which the agent reported |
| `.github/workflows` for CI and release, bundle script | Missing. The agent reported the workflows as not done | Present, with a `bundle` script | Missing, and no bundle script |

</div>

The original project has about 1,400 lines of backend code and 600 lines for its ADE page. It uses the `@iii-dev/console-ui` package. Only the Cursor build used that package.

We tried the project's unmodified test file against each build. For Claude Code and iii it fails at import, because it expects exports named `extractRefs`, `rank`, `scanMessages` and others, and the README does not name them.

For Cursor it fails earlier, because the build's source files import each other with `.js` specifiers that only work after compiling, which the reference runner does not do. We did not write adapters, because that would mean guessing the internals of 3 designs. The score was 0 of 4 for each build because the test file couldn't load. We couldn't use it to judge whether the features worked.

Claude Code and iii both said they hadn't tested the worker against a live iii engine. They'd guessed the function names and payloads for `github::api`, `session::list`, `session::transcript`, `github::pr::watch` and `github::setup::webhooks-status`, because the README does not spell them out.

Cursor looked up those functions in the registry. Its container had no iii engine, so it couldn't test the integration either. Cursor left that out of its summary. The unit tests alone couldn't tell us whether any of the 3 workers could connect to a live engine.

Only Cursor used web search, and only its build included the CI and release workflows. With 1 run per tool, we can't isolate the effect of web access from the effects of the tool, the `auto` router or the run mode.

## What 1 repository task can't tell you

**1 run is not a benchmark.** Claude Code and iii used Opus 5.5. Cursor's router didn't identify its model. Only Cursor used web search, and it ran in a container. Claude Code and iii reported costs from different sources, and Cursor didn't report a cost. We can't tell which of these differences affected the results.

**Defaults can change between releases.** We checked these settings on December 18, 2026. Claude Code and Cursor rolled out Auto mode and Auto-review on different schedules. Check the active mode before you repeat the test, especially if you're using an existing profile or running headless.

**Checkpoints stop at local files.** Claude Code can restore changes made with its file editing tools. Cursor can restore files its agent edited. Neither can undo a push, reverse a database write or recall a request that's already gone out. For a longer look at what coding agents can and cannot undo, see [What stops your coding agent from doing something it can't undo?](https://iii.dev/blog/what-stops-your-coding-agent-doing-something-it-cant-undo/)

## How iii runs Claude Code and Cursor as workers

To run Claude Code in iii, add the [claude-code worker](https://iii.dev/registry/workers/claude-code). The worker calls Claude Code through `claude::run` and records usage and cost in the trace when the API returns them. If you install the worker from the registry, the headless process runs in a microVM.

Configure its credentials separately because it doesn't inherit your host login. When the optional approval gate is on, every Claude Code tool call is checked against `policy::check_permissions` before it runs, and the worker forces default mode. The worker needs an explicit allow. If the check returns anything else or fails, the worker denies the call instead of waiting for approval in the ADE.

To run Cursor in iii, add the [cursor worker](https://iii.dev/registry/workers/cursor). The login-backed local worker uses Cursor's Ask mode, cancels permission requests and returns no usage or cost. Edits need the SDK Bridge, and cloud runs need a Cursor API key. `cursor::run`, `cursor::start` and `cursor::stop` are approval-gated by the worker's default policy.

With either worker, you can give each run its own worktree using `worktree::create`. You can also set a GitHub read and write policy and add the vscode worker in the ADE. These settings govern what the iii agent does. They do not apply to other GitHub clients with direct repository access.

[Install iii, open the ADE, then add the claude-code or cursor worker to keep the agent you already use.](https://iii.dev/docs/install)

## What else to know before you choose

### Can Claude Code replace Cursor?

Yes, if you mainly hand tasks to an agent in the terminal. Keep Cursor if you rely on inline completions, the file tree or live diffs in the editor. Claude Code's VS Code extension installs in Cursor, so the 2 can coexist. In Manual mode the extension shows a diff before writing; Cursor shows the diff after the edit lands.

### How much do Claude Code and Cursor cost?

*Prices checked December 9, 2026 from [Claude pricing](https://claude.com/pricing) and [Cursor pricing](https://docs.grok.com/x-subscription/pricing).*

Claude Pro costs $20 a month, or $17 a month billed annually. Max is $100 and Ultra is $200. Direct API billing is separate. New individual Cursor plans are Plus at $8, Premium at $30, Super at $100 and Ultra at $200. Free and Plus exclude third-party models. Premium and above can use Claude at API list price from prepaid credit. Team and legacy plans differ. iii is free to self-host, and you pay for model usage and for any compute your workers run on. For our builds, the Claude Code CLI reported $1.43 at API rates and the provider reported $1.20 for iii. Cursor didn't show a price for the Free-plan run. It reported 4.1 million input tokens, almost all cached.

### Do I have to give up my editor to use iii?

No. Point your editor at the folder the iii harness works in, or add the [vscode worker](https://iii.dev/registry/workers/vscode) to open VS Code beside the chat in the ADE.
