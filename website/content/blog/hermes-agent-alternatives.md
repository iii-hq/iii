---
title: '9 Hermes Agent alternatives for developers who need more control'
seoTitle: '9 Hermes Agent Alternatives for Developers Who Need Control'
description: 'Compare 9 Hermes Agent alternatives by where they run, which actions need approval, and how they isolate commands. See when it makes sense to keep Hermes.'
pubDate: 2026-12-09
tags: ['agents', 'harness', 'comparison', 'hermes', 'approvals', 'sandboxing']
ogImage: ../../assets/blog/hermes-agent-alternatives/og.png
faq:
  - q: 'Is Hermes Agent free?'
    a: 'Hermes Agent is free under the MIT license. Model inference and hosted terminal backends such as Modal, Daytona, and Vercel Sandbox can still cost money. A Nous Portal subscription is optional.'
  - q: 'Is Hermes the best AI agent?'
    a: 'It depends on the workload. In a Composio benchmark using its own MCP tools, Hermes passed 20 of 25 business-app tasks with Kimi K3 and ranked third among 8 harnesses. Across the 24 tasks with comparable cost data, it had the lowest estimated cost per success: $0.46 at list prices, not a billed amount. That result doesn''t establish how Hermes performs on coding or infrastructure work. Try the same task with your top 2 or 3 candidates.'
  - q: 'What is the closest open-source alternative to Hermes Agent?'
    a: 'OpenClaw (2026.11.10) is the closest match for an always-on assistant you message across 20+ channels. Consider NanoClaw (2026.11.0) if your priority is containerized agent commands, or ZeroClaw (0.9.0) if you want supervised approvals by default. In both cases, verify the actual isolation boundary on your platform before treating it as a security control. If you''re building an agent into your own backend, the iii harness lets you trace a tool call from the agent into the service that handles it. The iii engine is source-available under the Elastic License 2.0, not open source.'
---

![9 Hermes Agent alternatives compared on defaults: a table with one row per tool and a cell per control, with Hermes Agent as the baseline row and iii highlighted.](../../assets/blog/hermes-agent-alternatives/banner.png)

If an agent can change a production record through your API, you may want two things: to see the tool call in the same trace as the change and to require approval before it runs. Hermes doesn't connect those controls to your backend by default.

[Hermes Agent](https://github.com/NousResearch/hermes-agent) (v0.23.4) is an MIT-licensed, self-hosted assistant from Nous Research with a chat gateway, skills it writes itself, cron jobs, and 6 built-in terminal backends. In a [Composio benchmark](https://composio.dev/content/best-ai-agent-harnesses) published in August 2026, Hermes passed 20 of 25 business-workflow tasks with Kimi K3 and ranked third among the 8 harnesses tested.

You might want a coding agent, different approval or isolation options, or a clearer view of token costs. Or you might need the agent to run inside your own backend.

The iii harness runs as part of the application you build. Your agent and services call the same functions, so you can follow a tool call into your backend in the same trace. Chat, schedules, memory, approvals, and sandboxes each run in a worker, a process connected to the iii engine.

The quick picks and defaults table compare 9 alternatives in 3 groups. If a single change would solve your problem, you may be able to keep Hermes.

## Quick picks by reason for switching

For an agent inside your product, start with iii or the Claude Agent SDK. To keep an always-on chat assistant, compare OpenClaw, NanoClaw, and ZeroClaw. For coding work, look at OpenCode, Codex CLI, Pi, and goose.

| Reason for switching | Pick | Replaces or works next to Hermes | Why |
| --- | --- | --- | --- |
| You want to take an agent from development to production with the same tools and traces | iii | Can replace Hermes. A worker in the iii source repository can also run Hermes. | The agent and your services call the same functions, and you can trace those calls across both. |
| You want a Claude agent inside your product | Claude Agent SDK | Replaces it for product use | Claude Code's agent loop as a library |
| You want a bleeding-edge self-hosted assistant | OpenClaw | Replaces it | 20+ chat channels and native apps from 1 gateway |
| Agent commands should run in a container | NanoClaw | Replaces it | A Linux container per agent group and a credential gateway |
| Risky actions should wait for approval by default | ZeroClaw | Replaces it | Supervised approvals, with OS sandbox availability depending on the platform |
| You mostly used Hermes to write PRs with a narrow focus | OpenCode | Replaces it for coding, or works next to it | Broad model choice and allow, ask or deny rules |
| You want coding with a sandbox on by default | Codex CLI | Replaces it for coding, or works next to it | OS-enforced sandbox, with command network access off by default |
| You want a small coding agent you can rewrite | Pi | Replaces it for coding, or works next to it | Minimal core with packages, skills and an SDK |
| You want a desktop agent with open governance | goose | Replaces it for desktop use | MCP extensions, 3 permission modes, an AAIF project at the Linux Foundation |

Choose iii when you want to follow a tool call from the agent into an existing service. Choose the Claude Agent SDK when you want Claude Code's agent loop inside your product and plan to build the chat interface yourself.

## How we compared the alternatives

The table compares where each tool runs, which models it supports, its approval and isolation defaults, and its license. The individual entries cover tools and extensions and what changes if you leave Hermes.

We checked each project's documentation and release notes on November 25, 2026, using Hermes v0.23.4 as the baseline. Its local terminal runs commands on the host. In the default smart approval mode, an auxiliary model approves, denies, or escalates flagged commands. A separate blocklist still applies.

## Hermes and the alternatives compared on defaults

*Defaults checked November 25, 2026, against the versions named in each row. Defaults change between releases, so verify before relying on them.*

| Tool | Type and where it runs | Models | Approvals by default | Isolation | License |
| --- | --- | --- | --- | --- | --- |
| **Hermes Agent 0.23.4** (baseline) | Self-hosted assistant with a chat gateway | Nous Portal, OpenRouter, Anthropic, OpenAI, Ollama, vLLM, custom endpoints | Smart on local/SSH: a model approves, denies, or escalates flagged commands, and a narrow hardline blocklist remains | Optional Docker, Modal, Daytona or Vercel Sandbox. The local backend runs on the host | MIT |
| **iii 0.27.0 / iii harness 1.10.1** | Engine with the iii harness and a web interface (the ADE) | Provider workers behind llm-router, including a local llama.cpp server (provider-llamacpp) | A send with no function policy denies all function calls. Two cases instead start with all functions allowed: a spawn without a parent (from the ADE, CLI, or a workflow) and a send that selects a profile without a policy. With approval-gate 1.1.9 in its default manual mode, unmatched harness calls wait for review. Denied calls do not run. | Optional libkrun microVM sandbox (glibc Linux with KVM, Apple Silicon macOS) via sandbox-libkrun 0.5.0 | Engine and CLI: Elastic License 2.0; SDKs and most workers: Apache 2.0 |
| **Claude Agent SDK (Python 0.2.189, TypeScript 0.3.332)** | Library | Claude through Anthropic, Bedrock, Vertex or Foundry | Default mode: calls needing approval are denied unless an allow rule, hook, canUseTool callback or permission prompt tool approves them | Optional Bash sandbox, off by default | Python wrapper: MIT; SDK use subject to Commercial Terms with component-license exceptions. TypeScript: Commercial Terms |
| **OpenClaw 2026.11.10** | Self-hosted assistant with a gateway | Swappable model providers and agent harnesses | Host exec: no command prompts by default (mode=full). Sender pairing is a separate access control | Off by default. Configure a sandbox explicitly | MIT |
| **NanoClaw 2026.11.0** | Self-hosted assistant | Claude Agent SDK; Codex, OpenCode, Cursor and Ollama through skills | No application-level per-command permission checks; the container is the boundary | Linux container per agent group, with a credential gateway (OneCLI Agent Vault by default) | MIT |
| **ZeroClaw 0.9.0** | Agent runtime in 1 Rust binary | 20+ providers, including Ollama | Supervised: medium-risk actions need approval and high-risk ones are blocked | Auto-detected: stock builds try Firejail on Linux or Seatbelt on macOS and fall back to none when neither is available. No OS backend on Windows | MIT or Apache-2.0, at your choice |
| **OpenCode 2.4.1** | Terminal, desktop and server coding agent | models.dev catalog, including local models | V2 base policy allows actions and external paths; .env reads ask, except .env.example. Agent rules can narrow it | None built in | MIT |
| **Codex CLI 0.172.0** | Terminal coding agent | OpenAI first; Ollama or LM Studio through `--oss` | Auto preset (workspace-write + on-request) in version-controlled folders, with read-only access elsewhere until trusted | OS sandbox, with command network access off by default | Apache-2.0 |
| **Pi 1.6.0** | Terminal coding agent and SDK | Many APIs, subscriptions and local models | No built-in permission system | None built in. Use a container or VM | MIT |
| **goose 1.61.0** | Desktop app, CLI and server | Many providers, including local models | Autonomous mode | None by default. The CLI's `--container` option runs extensions in a Docker container, and SECURITY.md recommends a VM or container | Apache-2.0 |

## Build the agent into your own system

Pick from this group when the reason for switching is control over tools, data, and where the agent runs.

### 1. iii

**Best for:** Developers who want the assistant's tools, approvals, and traces inside the same system as their services.

[iii](https://iii.dev) connects the workers that make up your assistant. The iii harness runs the agent loop. Separate workers handle chat, schedules, memory, approvals, and sandboxing, so you can replace one without rebuilding the others.

With iii, you can trace a call from the agent into your service. You can also install approval-gate to hold unmatched harness calls for review or use a libkrun microVM to isolate a worker. Instead of Hermes's built-in chat gateway and skill-writing, you choose workers for the features you need.

#### What you control

- **Models.** Provider workers sit behind the llm-router worker (for example, provider-anthropic, provider-openai, provider-openrouter, and provider-llamacpp for a local llama-server).
- **Tools.** Register a tool as a function. Your agent and services call it by the same function ID, and the ADE shows those calls as spans in its trace view.
- **Approvals and isolation.** A send with no function policy denies every function call. Spawns without a parent (from the ADE, CLI, or a workflow) and sends that select a profile without a policy use the harness's `default_functions` baseline. It allows every function, so set a policy or install approval-gate before connecting real tools. In its default manual mode, approval-gate holds unmatched harness calls for human review and blocks denied calls. It does not intercept direct application calls. The optional sandbox-libkrun worker runs workers in libkrun microVMs on Apple Silicon macOS or glibc Linux with `/dev/kvm` access.

#### Trade-offs

- iii is pre-1.0, so SDKs may change. Compose pins each worker to an exact version in `worker-compose.lock`.
- The whatsapp worker (0.3.3) provides messaging functions. Unlike telegram-bot (0.4.7) and slack (0.2.5), it doesn't include a ready-made bridge to the iii harness.

**Setup.** 1 command installs the engine and offers to set up your first project:

```bash
curl -fsSL https://iii.dev/registry/install/iii/latest.sh | sh
```

Press Enter when the installer offers to set up your first project. Open the ADE at `http://127.0.0.1:3113` to connect your model provider. Add the Telegram worker in the ADE or with `iii call compose::add worker=telegram-bot`, then set its `bot_token` before starting it. Your provider sets the price for model usage. [Install iii and try the harness with your own model.](https://iii.dev/docs/install)

### 2. Claude Agent SDK

**Best for:** Teams committed to Claude that want its agent loop embedded in their own product.

The [Claude Agent SDK](https://code.claude.com/docs/en/agent-sdk/overview) lets you embed Claude Code's agent loop in your product.

Your application can use Claude's permission model, hooks, and subagents. Hermes includes a chat interface, scheduling, and memory; the SDK leaves those pieces to you.

#### What you control

- **Models.** Claude through Anthropic API, Amazon Bedrock, Google Vertex, or Foundry.
- **Tools.** Custom tools through in-process MCP servers, plus subagents and hooks. Hooks, deny and ask rules, permission modes, and allow rules are evaluated before `canUseTool`.
- **Approvals and isolation.** Auto-approved calls skip the callback. Calls that still need approval after the permission check are denied unless an allow rule, hook, `canUseTool` callback, or permission prompt tool approves them. The optional Bash sandbox is off by default.

#### Trade-offs

- Documented for Claude models only.
- You must build the chat surfaces, schedules, and memory interfaces yourself.

## Keep an always-on assistant you host

Start here if you still want an always-on assistant you can message. The main differences are which channels it supports, who approves commands, and where those commands run.

### 3. OpenClaw

**Best for:** Developers who want Hermes's always-on, chat-first model with more channels and an active community.

[OpenClaw](https://github.com/openclaw/openclaw) fills the same always-on role as Hermes. It connects to WhatsApp, Telegram, Slack, Discord, iMessage, Teams, and 20+ other channels. It also has native apps for macOS, iOS, Android, Windows, and Linux.

OpenClaw lets you switch model providers. Its broad channel support doesn't change where commands run: by default, they run on the host without an approval prompt.

#### What you control

- **Models.** You can switch both the model provider and the agent harness.
- **Tools.** Standard extension system. Most chat channels require unknown DM senders to pair before interacting, which controls access but does not gate commands.
- **Approvals and isolation.** Host exec runs with no approval prompts by default (`tools.exec.mode=full`). Sandboxing is off for all sessions until you configure it.

#### Trade-offs

- Like Hermes's local backend, it runs tools on your machine until you set up a sandbox.
- OpenClaw published 4 stable tags between November 23 and 25. Pin the version you deploy.

### 4. NanoClaw

**Best for:** Developers whose main reason to leave Hermes is commands running on the host.

[NanoClaw](https://github.com/nanocoai/nanoclaw) is a small assistant codebase that runs agent Bash commands inside Linux containers, with access only to the directories you mount.

Unlike Hermes's local terminal, NanoClaw runs agent commands in a container. Its credential gateway adds API keys to outbound requests without giving the container the keys.

#### What you control

- **Models.** Claude through the Claude Agent SDK by default; Codex, OpenCode, Cursor, and local Ollama models available as skills. The provider is set per agent group.
- **Tools.** A credential gateway (OneCLI Agent Vault by default; Iron Proxy is the alternative) injects credentials on outbound requests, so raw API keys never enter the containers. Chat channels are skills you can add to your fork.
- **Approvals and isolation.** Agents run in containers, not behind application-level permission checks, so the container and its mounts are the boundary. Blocking all other outbound traffic is opt-in.

#### Trade-offs

- Claude-centric by default.
- You customize NanoClaw by editing your own fork, which means tracking upstream changes yourself.

### 5. ZeroClaw

**Best for:** Developers who want medium-risk actions to wait for approval and high-risk actions to be blocked.

[ZeroClaw](https://github.com/zeroclaw-labs/zeroclaw) is an agent runtime that ships as a single Rust binary and defaults to supervised operation, where medium-risk actions need approval and high-risk ones are blocked.

Hermes uses a model to decide which flagged commands need review. ZeroClaw applies rules based on the action's risk level. Those rules are separate from the OS sandbox, which depends on your platform.

#### What you control

- **Models.** 20+ providers, including Ollama for local models.
- **Tools.** 30+ chat channels, MCP, and optional HMAC receipts. The receipts cover successful tool results, not every action.
- **Approvals and isolation.** Supervised by default. OS sandbox auto-detection tries Firejail on Linux or Seatbelt on macOS and falls back to none when neither is available (on a Docker runtime, it falls back to the container boundary). Landlock and Bubblewrap require custom builds. No OS backend on Windows.

#### Trade-offs

- ZeroClaw is pre-1.0 (0.9.0 as of November 25, 2026), so check integrations and platform support carefully, and look out for breaking changes.
- Check which sandbox is active. If ZeroClaw can't find a supported OS sandbox, you may have no OS-level isolation.
- Medium-risk actions have to wait for someone to approve them.

## Move coding work to a coding agent

If you use Hermes mainly for focused pull requests, a coding agent can take over that work. You can still keep Hermes for chat and schedules.

### 6. OpenCode

**Best for:** Terminal coding with broad model choice and rule-based approval controls.

[OpenCode](https://opencode.ai) V2 is an open-source coding agent with a terminal UI, desktop app, and server mode. The V1 line (1.19.x) continues in parallel.

OpenCode lets you choose a model from the models.dev catalog and set rules for what it can do. If you rely on Hermes for chat or cron jobs, you can keep it for those and use OpenCode for repository work.

#### What you control

- **Models.** The full models.dev catalog, including local models.
- **Tools.** Plugins, custom tools, MCP, and skills. Rules resolve to allow, ask, or deny, with the last match winning.
- **Approvals and isolation.** V2 starts from an allow-all base policy. `.env` reads ask by default, except `.env.example`. No built-in sandbox, and the default policy allows access to directories outside the project, so add ask or deny rules for shell access and external edits before connecting real repositories.

#### Trade-offs

- No built-in sandbox.
- Check your version before using the V2 docs. V1 and V2 use different configurations, and V1 plugins do not work on V2.

See also: [Pi vs OpenCode vs iii](https://iii.dev/blog/pi-vs-opencode-vs-iii) and [OpenCode vs Claude Code vs iii](https://iii.dev/blog/opencode-vs-claude-code-vs-iii) for detailed workflow comparisons.

### 7. Codex CLI

**Best for:** Developers who prioritize a default OS sandbox over model choice.

[Codex CLI](https://developers.openai.com/codex/cli) is OpenAI's local coding agent. It runs commands in an OS sandbox by default.

In a version-controlled workspace, Codex can write project files and request approval when needed. Other directories start read-only until you trust them.

#### What you control

- **Models.** OpenAI first. Ollama or LM Studio via `--oss`. Other providers go in `~/.codex/config.toml` at the user level, and project config does not support `model_providers`.
- **Tools.** Hooks, MCP, skills, and `codex exec` for CI use.
- **Approvals and isolation.** The Auto preset pairs workspace-write access with on-request approvals in version-controlled folders, and read-only access elsewhere until you mark a directory as trusted. Command network access is off by default. OS sandbox is active by default.

#### Trade-offs

- You can configure other providers for your user account, but not separately for each project.

### 8. Pi

**Best for:** Developers who want to own the loop and build their own guardrails.

[Pi](https://github.com/earendil-works/pi) is a small coding agent with packages, skills, and extensions. Its SDK and RPC mode let you embed it in another system.

You can inspect and change the agent loop yourself. You also decide which actions need approval and what the process can access.

#### What you control

- **Models.** Many APIs, subscriptions, and local models.
- **Tools.** Packages, skills, and extensions. Extensions can add approval gates. Pi's README points to containers and micro-VMs for containment (Gondolin micro-VM extension, plain Docker, or OpenShell).
- **Approvals and isolation.** Pi has no built-in permission system and runs with the permissions of the user who starts it. No sub-agents and no plan mode by design.

#### Trade-offs

- Containment is your job. Run Pi inside a container or VM before connecting it to anything sensitive.
- Pi skips sub-agents and plan mode by design. If you need those, OpenCode or iii fit better.

See also: [Pi vs OpenCode vs iii](https://iii.dev/blog/pi-vs-opencode-vs-iii) for a comparison of extensible coding workflows.

### 9. goose

**Best for:** Developers moving coding or local automation work from Hermes to an open-governance desktop agent.

[goose](https://github.com/aaif-goose/goose) is a general-purpose agent with a desktop app, CLI, and server, built around MCP extensions and governed by the Linux Foundation's Agentic AI Foundation (AAIF).

You can [schedule recipes](https://goose-docs.ai/docs/guides/recipes/session-recipes/) in goose Desktop or the CLI. A recipe repeats a workflow you define; that's different from Hermes writing new skills for itself.

#### What you control

- **Models.** Many providers, including local models.
- **Tools.** MCP extensions and recipes for repeatable tasks. Manual and Smart permission modes support per-tool permissions.
- **Approvals and isolation.** 3 permission modes are available, covering Autonomous, Manual Approval, and Smart Approval. Autonomous is the default where tool calls run with no approval step. Switch to Manual or Smart before connecting real tools. The CLI's `--container` option runs extensions in a Docker container.

#### Trade-offs

- If goose will handle sensitive data, switch out of Autonomous mode before connecting tools. In that mode, calls run without asking you.
- The Telegram Gateway is experimental. Check whether it supports the conversations you need before replacing Hermes's chat gateway.

## Keep Hermes and add a component instead

**Run Hermes inside iii:** The iii-hq/workers repository includes a hermes worker (0.2.0) that runs a Hermes turn as `hermes::run` and sends to Hermes's 27+ chat platforms with `hermes::send`. It also has an inbound route (`hermes::inbound`, republished on `hermes::on-raw-event`) and a per-session turn feed (`hermes::on-agent-event`). The [worker source](https://github.com/iii-hq/workers/tree/main/hermes) is available, but the public registry did not list it on November 25, 2026.

**Hand repository work to a coding agent:** Keep Hermes for chat and schedules, and route code changes to OpenCode, Codex CLI, or Pi. This keeps your chat and schedules in place while the coding agent uses its own model and permission settings.

**Move commands off the host:** Hermes supports Docker for container isolation, and Modal, Daytona, or Vercel Sandbox for hosted execution.

- These backends skip the dangerous-command approval check, so review their mounts, credentials, and network access separately before using them.
- `approvals.deny` rules and the hardline blocklist still apply inside them.

**Tighten approvals:** Set `approvals.mode` to manual or add `approvals.deny` rules to restrict specific commands without switching tools entirely. Cron, one-shot (`hermes chat -q`) and webhook runs already deny flagged commands by default, so manual approval changes affect interactive sessions.

## What the defaults table does not show

**Token spend depends on more than the tool.** The model, context limits, compression, and caching all affect the bill. Even with the same agent, changing the model or the amount of context it processes can change the cost. The table compares defaults, not bills.

**Approvals are separate from isolation.** Hermes's local backend and OpenClaw's default configuration both run commands on the host until you add a sandbox.

- An approval determines whether a command may run. Depending on the tool and its settings, a person or a model can make that decision.
- A sandbox limits what a running command can access. Files or directories you mount can still be within reach.

Check both settings: which commands need approval, and what can an approved command reach?

**Defaults change fast.** Hermes shipped 5 releases from November 5 (v0.23.0) through November 24 (v0.23.4). The v0.23.1 notes, dated November 9, cover about 618 pull requests since v0.23.0; the tag followed on November 10 UTC. OpenClaw, goose, Pi, OpenCode, and Codex CLI also released updates in that period.

For example, goose removed its Chat Only permission mode. Check the version you deploy before relying on a default.

**What the benchmark measured.** In August 2026, [Composio tested 8 harnesses](https://composio.dev/content/best-ai-agent-harnesses) on 25 business-app tasks using tools it sells. Each harness had 1 scored attempt per task, so a single result moved its pass rate by 4 percentage points.

The cost comparison used list prices and the 24 tasks with complete usage data, not billing records. Composio's [newer 30-task benchmark](https://composio.dev/bench) uses different models. Neither result tells you how a harness will perform on your own repository.

## Common questions about Hermes Agent alternatives

### Is Hermes Agent free?

Hermes Agent is free under the MIT license. Model inference and hosted terminal backends such as Modal, Daytona, and Vercel Sandbox can still cost money. A Nous Portal subscription is optional.

### Is Hermes the best AI agent?

It depends on the workload. In a [Composio benchmark](https://composio.dev/content/best-ai-agent-harnesses) using its own MCP tools, Hermes passed 20 of 25 business-app tasks with Kimi K3 and ranked third among 8 harnesses. Across the 24 tasks with comparable cost data, it had the lowest estimated cost per success: $0.46 at list prices, not a billed amount. That result doesn't establish how Hermes performs on coding or infrastructure work. Try the same task with your top 2 or 3 candidates.

### What is the closest open-source alternative to Hermes Agent?

OpenClaw (2026.11.10) is the closest match for an always-on assistant you message across 20+ channels. Consider NanoClaw (2026.11.0) if your priority is containerized agent commands, or ZeroClaw (0.9.0) if you want supervised approvals by default. In both cases, verify the actual isolation boundary on your platform before treating it as a security control. If you're building an agent into your own backend, the iii harness lets you trace a tool call from the agent into the service that handles it. The iii engine is source-available under the Elastic License 2.0, not open source.
