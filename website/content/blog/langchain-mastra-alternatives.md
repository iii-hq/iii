---
title: '10 LangChain and Mastra alternatives for deployed agent workflows'
seoTitle: '10 LangChain and Mastra Alternatives for Deployed Agent Workflows'
description: 'Compare 10 alternatives to LangChain and Mastra for production agents. See what survives a crash, which calls retry, and how long approvals can wait.'
pubDate: 2026-12-16
tags: ['agents', 'comparison', 'langchain', 'mastra', 'durable-execution', 'approvals']
ogImage: ../../assets/blog/langchain-mastra-alternatives/og.png
faq:
  - q: 'Is LangChain still popular?'
    a: 'By downloads, yes. pypistats showed about 162 million downloads of langchain and 64 million of langgraph in the 30 days ending December 9, 2026, and @mastra/core had about 15.2 million npm downloads from November 10 to December 9, 2026. These are package downloads, not unique installs, developers, or active projects. CI pipelines and dependency resolution can inflate download counts, while package caches can hide installs from the totals.'
  - q: 'What are some open source alternatives to LangChain?'
    a: 'Most of the libraries in this comparison are open source. Pydantic AI, the OpenAI Agents SDK, CrewAI, Microsoft Agent Framework, DBOS, and Temporal use MIT. Google ADK and Strands use Apache 2.0, and Mastra''s core uses Apache 2.0 except for enterprise directories under ee/ that carry a separate license. LangGraph''s Agent Server and the iii engine and CLI are source-available under Elastic License 2.0. iii''s SDKs and the workers in iii-hq/workers use Apache 2.0. The Inngest server uses SSPL with a future Apache 2.0 license, and its SDK uses Apache 2.0.'
  - q: 'Do any LangChain alternatives prevent an agent from calling functions it shouldn''t?'
    a: 'Several do, at different layers. A new iii send without a profile or policy allows no tools, and namespace grants apply to connections routed through rbac-proxy. AgentCore enforces Cedar policies on calls through AgentCore Gateway. LangGraph''s Tool Gateway (beta, paid plans) enforces policies above application code. Temporal and DBOS scope access at the namespace and function level respectively.'
  - q: 'Can existing LangChain, LangGraph, or Mastra code run inside iii?'
    a: 'Yes. Existing LangChain or Mastra code can run as an iii worker or call iii functions through the mcp-server worker, so you can migrate incrementally rather than rewriting everything at once.'
  - q: 'What does "durable execution" actually mean for agent workflows?'
    a: 'Durable execution means a workflow can resume from a known point after a crash or deploy, rather than starting over. Temporal replays recorded event history, DBOS resumes from the last completed step checkpointed in Postgres, and Inngest skips memoized steps. None of these approaches guarantees exactly-once delivery: if a refund goes through before the workflow records success, a retry can issue it again. Reuse the same idempotency key when the payment service supports one; otherwise, check the payment record first.'
  - q: 'How do pricing models differ across these tools?'
    a: 'Pricing units are not interchangeable. Inngest counts a run and each of its steps as separate executions. DBOS Conductor counts each workflow and each step as a checkpoint. Temporal Cloud bills per action, plus storage. Cloud runtimes like Agent Runtime and AgentCore bill per vCPU-hour and memory-hour. Price your own workload in each tool''s units before comparing monthly costs.'
  - q: 'Is DSPy better than LangChain?'
    a: 'They solve different problems. In DSPy, you describe tasks as signatures and optimize the resulting Python programs, which is separate from checkpointing a workflow or waiting for approval. A Python step in a LangChain workflow can call a DSPy program if you need both.'
---

![LangChain and Mastra alternatives, 10 compared after deployment: numbered tiles for each alternative in the order the post covers them, starting with iii as the one white tile.](../../assets/blog/langchain-mastra-alternatives/banner.png)

The LangChain or Mastra workflow that passed in development now handles live support tickets, refunds, record updates, or scheduled jobs.

If the process restarts during a refund, how do you know whether it went through? Can you retry a payment without charging the card twice? When someone approves an overnight action, where's the record, and who can read the trace across 4 services?

We compared 10 alternatives to LangChain and Mastra on 6 questions: where the code runs, what survives a crash, what retries by default, how long approvals can wait, what limits an agent's tool calls, and where traces go.

One of the alternatives compared here is the [iii](https://iii.dev/) AI Agent Harness. It's part of the software you build: the agent can call the TypeScript, Python, Rust, or Go functions your backend already runs. You choose which calls to allow and which need approval. The ADE lets you follow a call across instrumented workers.

This article covers workflows that manage tasks in production. For coding agents, see [9 Best Agent Harnesses for Developers Who Want More Control](https://iii.dev/blog/best-agent-harnesses/).

## Quick picks by situation

Choose based on where workflow state lives, who needs to approve actions, and which functions the agent can call.

| Your situation | Pick | Replaces or works with LangChain and Mastra | Why |
| --- | --- | --- | --- |
| You want agents to call existing backend functions, with approvals for sensitive actions | [iii](https://iii.dev/) | Not a drop-in replacement. You can migrate existing workflows in stages with the iii-sdk | Register service functions as tools, configure approvals and access rules, and trace instrumented worker calls |
| Your services already run on Postgres, and you don't want another service | [DBOS](https://www.dbos.dev/) | Replaces their runtime, paired with another agent framework | Each step checkpoints to your own Postgres |
| A workflow spans weeks and must resume when a worker crashes | [Temporal](https://temporal.io/) | Runs an existing [LangGraph](https://www.langchain.com/langgraph) graph through an integration, or orchestrates your own agent code | Event history replay and default retries, if you follow its determinism rules |
| Your TypeScript team runs on serverless or already uses Mastra | [Inngest](https://www.inngest.com/) | Works under Mastra | Memoized steps that Inngest orchestrates, with your code on serverless |
| Your Python team wants typed agents and its own choice of durable engine | [Pydantic AI](https://pydantic.dev/docs/ai/overview/) | Replaces LangChain in Python | Approvals that pause the run, with a durable engine such as Temporal, DBOS, or Prefect for crash recovery |
| You build mostly on OpenAI models, in Python or TypeScript | [OpenAI Agents SDK](https://openai.github.io/openai-agents-python/) | Replaces either | A small set of building blocks and saved run state for approvals |
| Fixed business steps with a team of agents inside each one | [CrewAI](https://crewai.com/) | Replaces LangChain in Python | Flows around agent crews, with RBAC and email review on CrewAI AMP |
| You run on Azure with Entra ID, in Python or .NET | [Microsoft Agent Framework](https://learn.microsoft.com/en-us/agent-framework/overview/) | Replaces either | Checkpointed workflows with typed approval requests and Foundry hosting |
| You're on Google Cloud and work in Java, Go, or TypeScript | [Google ADK](https://adk.dev/) | Replaces either | Python, TypeScript, Java, Go, and Kotlin SDKs, with Agent Runtime operations of up to 7 days |
| You're on AWS and need per-session isolation and tool-call policy | [Strands Agents](https://strandsagents.com/) and [AgentCore](https://aws.amazon.com/bedrock/agentcore/) | Replaces either, or hosts your LangGraph code | A microVM per session and Cedar policies on tool calls |
| Your workflow is short, already works, and has no risky steps | [Stay with LangChain or Mastra](#keep-langchain-or-mastra-and-fix-the-gap-instead) | Keep it | Fix the specific gap instead, as described below |

## How we compared the alternatives

We asked the same 6 questions about each tool.

- **Where it runs:** Does the workflow run in your process, on a service you operate, or on the provider's infrastructure? That choice affects who handles upgrades and where data lives.
- **After a crash or deploy:** Checkpoints, replayed history, and memoized steps recover differently, and each can run a step again.
- **Retries by default:** When something fails, does the runtime retry a model request, an activity, a tool call, or the whole run? Check the attempt limit or timeout for that layer.
- **Waiting for a person:** An approval might wait minutes or weeks, so check what holds it and what can end the wait.
- **Limits on agent calls:** Check whether anything outside your prompt stops an agent from calling a function it shouldn't.
- **Tracing:** Check whether 1 trace follows a run across services, and where the traces go by default.

The baselines are LangGraph (langchain 1.5.3, langgraph 1.3.1, @langchain/langgraph 1.7.8) with [LangSmith Agent Server](https://docs.langchain.com/langsmith/deploy-overview), and Mastra (@mastra/core 1.89.0). Both appear as rows in the tables so you can see what you gain or give up relative to what you have today.

## LangChain, Mastra and the alternatives after deployment

Versions checked December 10, 2026:

- **LangGraph (baseline):** langchain 1.5.3, langgraph 1.3.1, @langchain/langgraph 1.7.8, with LangSmith Agent Server
- **Mastra (baseline):** @mastra/core 1.89.0
- **iii:** engine 0.27.1 with harness 1.15.3, approval-gate 1.1.13, queue 0.22.6, cron 0.22.4, state 0.23.5, slack 0.2.6, telegram-bot 0.4.7, rbac-proxy 1.1.11, and ade 1.11.20
- **DBOS:** Python 3.7.0, TypeScript 5.7.0
- **Temporal:** server 1.32.3, Python SDK 1.38.0, TypeScript SDK 1.28.0
- **Inngest:** TypeScript SDK 4.27.0
- **Pydantic AI:** 2.80.0
- **OpenAI Agents SDK:** Python 0.27.0, JavaScript 0.23.2
- **CrewAI:** 1.15.51
- **Microsoft Agent Framework:** Python 1.27.0, .NET 1.29.0
- **Google ADK:** Python 2.16.0, TypeScript 2.5.0, Java 1.16.0
- **Strands Agents:** Python 1.69.0, TypeScript 1.28.0, with AgentCore

*Table 1. Where it runs, after a crash or deploy, retries by default*

| Tool | Where it runs | After a crash or deploy | Retries by default |
| --- | --- | --- | --- |
| **LangGraph** (baseline) | Your servers, or LangSmith Agent Server (Cloud on Plus, self-hosted on Enterprise) | Resumes from the last checkpoint. Steps can run again (at least once). | No retries until you set a `RetryPolicy` |
| **Mastra** (baseline) | Node, Bun, Deno, or Cloudflare, or the Mastra platform | With persistent storage, the server restarts eligible active workflow runs on boot (on by default) and reruns the interrupted step | No retries until you set `retryConfig` |
| **iii** | The engine and workers you run, with a Docker image | The AI Agent Harness resumes from saved state. A call marked dispatched is not resent, and its external outcome may be unknown. | Harness turn: 3 retries after the initial delivery. Built-in topic subscriber: 3 failed deliveries total before the dead-letter queue. |
| **DBOS** | A library in your services, with checkpoints in your Postgres | Resumes each workflow from its last completed step | Step retries are off until you turn them on, at which point they default to 3 attempts with 2x backoff. |
| **Temporal** | The Temporal Service you run, or Temporal Cloud | Replays event history, so workflow code must be deterministic | Activities have no default attempt cap, though timeouts and non-retryable errors still apply |
| **Inngest** | Your code on your hosts or serverless; Inngest Cloud or a self-hosted server schedules the steps and calls your code | Completed steps are memoized and skipped | 4 retries per step |
| **Pydantic AI** | Your process | A run in progress is lost unless you add a durable engine (Temporal, DBOS, Prefect, and others) | 1 validation retry by default, and model request retries depend on the SDK and provider |
| **OpenAI Agents SDK** | Your process | No mid-run checkpointing in 0.27. Saved run state resumes approvals. | General model retries are opt-in; Python also retries `conversation_locked` errors |
| **CrewAI** | Your process, or CrewAI AMP | `@persist` saves Flow state to SQLite by default, and opt-in checkpoints are best-effort | Agents retry errors up to 2 times. No built-in Flow step retry is documented. |
| **Microsoft Agent Framework** | Your servers, or Foundry hosted agents (Python and C#) | Opt-in superstep checkpoints are available, and resilient hosted calls restart the handler | No step retry policy documented |
| **Google ADK** | Anywhere, or Agent Runtime | Resumable runs in Python and Kotlin, and a tool can run again after resume | Opt-in per graph node |
| **Strands Agents and AgentCore** | Anywhere, or AgentCore Runtime (a microVM per session) | Sessions last up to 8 hours on microVMs, and checkpointing is experimental | Model calls: up to 6 attempts on throttling (TypeScript also retries network errors) |

*Table 2. Waiting for a person, limits on what the agent can call, tracing*

| Tool | Waiting for a person | Limits on what the agent can call | Tracing |
| --- | --- | --- | --- |
| **LangGraph** (baseline) | `interrupt()` waits indefinitely, and middleware offers approve, edit, reject, or respond | Auth handlers on Agent Server, with tool policies through Tool Gateway (beta, paid plans) | LangSmith, with OpenTelemetry support |
| **Mastra** (baseline) | `requireApproval` on a tool, with options to approve or decline with a reason | Auth is opt-in. Built-in fine-grained tool permissions require Enterprise in production, and application code can check access too. | Exporters, including OpenTelemetry |
| **iii** | Manual gate with no timeout. Review in the ADE or a configured Slack or Telegram bridge, and cancellation or session deletion clears the hold. | A new send without a profile or policy allows no tools. Namespace grants apply to connections routed through rbac-proxy. | The ADE shows related, instrumented worker calls in a trace. Configure OTLP export to send it to a collector. |
| **DBOS** | `DBOS.recv` waits for a message, with a timeout | Python: `required_roles` on functions. Conductor RBAC: Teams and above. | Conductor console, with OpenTelemetry opt-in |
| **Temporal** | Signals or Updates deliver the decision. No default wait timeout, because history limits count events and bytes rather than days. | Namespace access via credentials and roles, with individual tools authorized in the application | Web UI event history, with OpenTelemetry through an SDK plugin or interceptors |
| **Inngest** | `step.waitForEvent` with a timeout, up to the plan's run length | Environments and keys; RBAC on Enterprise | Run traces in the dashboard |
| **Pydantic AI** | `requires_approval` defers the call, and you resume with the decision later | Filter the toolset per caller in code | Opt-in OpenTelemetry or Logfire |
| **OpenAI Agents SDK** | `needs_approval` pauses the run with interruptions, and you approve or reject them before resuming from the saved `RunState` | Per-tool `is_enabled`, MCP tool filters, and guardrails | On by default, sent to OpenAI, and you can turn it off or add your own processor |
| **CrewAI** | `@human_feedback` gates a Flow step and waits on the console by default, while async providers, AMP webhooks, and email can resume it later | Task-level tools; RBAC on AMP Enterprise | AMP tracing is opt-in |
| **Microsoft Agent Framework** | Typed requests and responses, with pending requests saved in checkpoints | A dedicated Entra ID identity, with roles assigned for the resources it can access | OpenTelemetry to Application Insights on Foundry |
| **Google ADK** | `require_confirmation` in Python, Go, and Java (`requireConfirmation` in Kotlin); TypeScript checks in tool code. Experimental in TypeScript, Go, and Kotlin | Agent identity with IAM; Agent Gateway (GA for Agent Runtime, Preview on GKE, Cloud Run in Preview and Limited Preview); Semantic Governance policies in preview | OpenTelemetry to Cloud Trace (verify the enable flag for your deployment) |
| **Strands Agents and AgentCore** | Interrupts pause before or inside a tool call, and the caller resumes with a response | Cedar policies on calls through AgentCore Gateway | OpenTelemetry to CloudWatch |

## Build the workflow into the system you run

Pick from this group when you want state and recovery inside infrastructure you already operate.

### 1. iii

**Best for:** Teams that share a backend across tenants and need to control which functions each agent can call.

iii is an application engine built for agents. There is no separate tool layer for the agent: the AI Agent Harness runs inside your backend and calls the functions your services already register, written in TypeScript, Python, Rust, or Go.

A run can start from an HTTP route, a cron schedule, a queue message, an observer of another function, or `harness::send`.

As described in [The Harness Is the Backend](https://iii.dev/blog/the-harness-is-the-backend/), the AI Agent Harness is a durable turn loop that stores each message, assembles context, streams model completions, executes the functions the model requests, and resumes mid-turn after a crash.

The harness applies access rules per session, and the ADE traces calls across instrumented workers without a separate observability product.

You run the engine as a service rather than importing it as a library, so you manage hosting, upgrades, and backups. The SDKs may change before 1.0. Ordinary observers do not retry, so work that must survive a restart needs persistent state and a durable queue adapter.

#### In production

- After a crash or deploy, the AI Agent Harness resumes from saved state. If it finds a tool call marked dispatched after a restart, it does not resend that call. The external outcome is unknown, so reconcile it with the external service before retrying. The harness-turn queue allows 3 retries after the first delivery, with exponential backoff starting at 1 second. Built-in topic subscribers reach the dead-letter queue after 3 failed deliveries total. Reusing a `harness::send` `idempotency_key` can recover the original session and turn while the record exists, though it does not deduplicate a downstream refund.
- In manual mode, approval-gate holds unmatched harness calls for review in the ADE or a configured Slack or Telegram bridge. The gate checks calls that the harness dispatches. It doesn't review direct calls to the same function. Holds have no timeout and clear on cancellation or session deletion. A new send without a profile or policy allows no tools, and existing sessions can inherit a policy. Namespace grants apply to connections routed through rbac-proxy. The agent cannot approve its own held call, because approval-gate denies agents the `approval::*` and `configuration::*` functions even when an allow list names them.
- The ADE shows related, instrumented worker calls in a trace. By default, spans stream live and are stored locally in SQLite for 30 days with a 1 GiB archive cap. Configure OTLP export to send traces to an external collector. As described in [8 AI agent observability best practices for tracing tool execution](https://iii.dev/blog/ai-agent-observability-best-practices/), a trace can show which calls ran, but it can't tell you why every decision was made or prove legal compliance.

### 2. DBOS

**Best for:** Teams already on Postgres who want durable agent steps inside existing services.

DBOS is a library that saves each completed step to Postgres. You can use SQLite for development. Official integrations cover Pydantic AI, the OpenAI Agents SDK (its package is marked Beta on PyPI), Google ADK, LlamaIndex, and the Vercel AI SDK.

You don't need a separate orchestration service, but you do run Postgres and the workers. Your workflow code must be deterministic, and DBOS has no official LangGraph or Mastra integration.

#### In production

- A restarted process resumes each workflow from its last completed step, and workflow IDs work as idempotency keys. Step retries are off by default; once turned on, they default to 3 attempts with 2x backoff.
- `DBOS.recv` waits for a message sent with `DBOS.send`, up to the configured timeout. In DBOS Python, `required_roles` can guard a registered function when the application supplies the caller's authenticated roles. Conductor adds a workflow console on Pro and RBAC on Teams ($499 a month).
- OpenTelemetry is opt-in. To export traces outside Conductor, enable it.

## Add a durable execution service under your agent code

Pick from this group when you want to keep writing agent logic in code and need a separate service to replay or resume it.

### 3. Temporal

**Best for:** Long-running, high-stakes operations, especially for LangGraph teams who want to keep their graph.

Temporal is a durable execution platform, with official integrations that run LangGraph graphs and OpenAI Agents SDK agents as Temporal workflows, plus Pydantic AI, Google ADK, Strands, and others. SDKs cover Python, TypeScript, Go, Java, .NET, Ruby, and PHP.

Temporal replays event history and retries activities by default without a fixed attempt limit. Your workflow code must be deterministic and follow Temporal's versioning rules. For long conversations, you may need to store payloads outside the history to stay under the cap. If you self-host, you also run the Temporal Service and its database.

#### In production

- Workflows replay their event history after a crash or deploy, so workflow code must be deterministic and side effects go in activities. Activities retry by default with no attempt limit, starting at 1 second with 2x backoff, but each activity needs a Start-To-Close or Schedule-To-Close timeout. A workflow's history is capped at 51,200 events or 50 MB.
- Signals and Updates deliver a person's decision. The LangGraph integration exposes a pending `interrupt()` through a Temporal query and resumes it with a Signal. No default wait timeout applies, because history limits count events and bytes rather than days. Namespaces, API keys, mTLS, and roles scope access, while the application decides which activities a given agent may request.
- Each workflow gets a full event history in the Web UI, and OpenTelemetry works through an SDK plugin or interceptors.

### 4. Inngest

**Best for:** TypeScript teams, including those using Mastra, that want durable steps without moving code off their serverless host.

Inngest schedules the steps in an event-driven function and saves each completed step's result by ID. Your code stays on your own hosts or serverless platform. Mastra offers an official Inngest integration.

After a restart, Inngest skips completed steps, and its dashboard shows each step and retry. If you rename a step, Inngest treats it as new, so a payment in that step can run again. Your plan limits how long a run can wait.

#### In production

- Completed steps are skipped when a run retries or resumes. Each step retries 4 times by default, with backoff. Limits include 4 MiB per step result and up to 2 hours per step, or less if your host times out sooner.
- `step.waitForEvent` pauses a run until a matching event arrives or a timeout passes, up to the plan's maximum run length (30, 90, or 366 days). Each environment gets its own keys, and RBAC and audit trails are on Enterprise.
- Run traces show every step and retry in the Inngest dashboard.

## Switch to a lighter framework and add durability yourself

Pick from this group when the agent code itself is the problem and you can add a durable engine where you need one.

### 5. Pydantic AI

**Best for:** Python teams leaving LangChain who want typed agents and their own choice of durable engine.

Pydantic AI provides typed, model-agnostic Python agents with no hosted runtime. You choose the durable engine, with 10 supported engines including Temporal, DBOS, Prefect, and Restate. The docs include migration skills for LangChain, LangGraph, and Mastra.

Pydantic AI leaves the choice of model and recovery engine to you. For a Mastra team, switching also means moving to Python. Guardrails and spend limits are in a separate alpha package.

#### In production

- Without a durable engine, a run in progress is lost if the process crashes. Tool calls and structured output get 1 retry by default, and that budget covers validation errors. Request retries are opt-in, though the provider's SDK may retry on its own.
- `requires_approval` on a tool (or `ApprovalRequired` inside it) defers the call, and the run returns the pending requests. Resume later with the decisions, and a denied call goes back to the model as a message. Scope tools per caller by filtering the toolset in code.
- Tracing is opt-in, through OpenTelemetry or Logfire.

### 6. OpenAI Agents SDK

**Best for:** Teams building mostly on OpenAI models, in Python or TypeScript, who can save `RunState` for long approvals and add a durable engine such as Temporal for crash-safe work.

The OpenAI Agents SDK provides a small set of building blocks (agents, handoffs, guardrails, and approvals) in Python and TypeScript, built around OpenAI's Responses API. Other models work through adapters labeled beta.

The SDK has a small API with built-in approvals and sends traces to OpenAI by default. It's still pre-1.0, so test saved `RunState` compatibility before upgrading workers that share approval checkpoints.

#### In production

- Version 0.27 of the Python SDK doesn't checkpoint a run in progress. When a run pauses for approval, save its state so you can resume it later. For crash recovery, use a durable integration such as Temporal (Python or TypeScript). General model retries and tool timeouts are opt-in. The Python runner separately retries `conversation_locked` errors.
- `needs_approval` pauses the run with interruptions, and you approve or reject them before resuming from the saved `RunState`. The docs warn that approval "does not guarantee exactly-once execution." Limit tools with `is_enabled`, MCP tool filters, and guardrails.
- Tracing is on by default, sent to OpenAI. You can turn it off or add your own processor.

### 7. CrewAI

**Best for:** Python teams running fixed business steps with a team of agents in each one, who want a managed control plane.

CrewAI provides Flows (start, listen, and router steps) with teams of agents inside the steps, plus the CrewAI AMP platform for running them.

CrewAI AMP offers email review, with role-based access control on Enterprise. CrewAI doesn't document a durable engine integration.

Its optional checkpoints can restore saved progress, but best-effort writes can miss work before a crash. Approval covers a whole Flow step unless you add a hook for an individual tool call.

#### In production

- Adding `@persist` saves Flow state, to a local SQLite file by default. Checkpointing is a separate opt-in feature that skips finished tasks on restore, but its automatic writes are best-effort. Agents retry errors up to 2 times, and no built-in Flow step retry is documented.
- `@human_feedback` gates a whole Flow step and waits on the console by default. Async providers, AMP webhooks, and email review resume it later. Per-tool gates use hooks. AMP adds RBAC on Enterprise.
- AMP tracing is opt-in. The library sends anonymous usage telemetry unless you opt out.

## Use your cloud provider's agent stack

Pick from this group when your workloads already live on 1 cloud and you want its identity, policy, and hosting.

### 8. Microsoft Agent Framework

**Best for:** Python or .NET teams on Azure and Entra ID.

Microsoft Agent Framework is the direct successor to Semantic Kernel and AutoGen, built by the same teams. Version 1.0 shipped for Python and .NET in April 2026, with graph workflows and hosted agents on Microsoft Foundry.

Workflow checkpoints can preserve typed approval requests, and each Foundry-hosted agent gets its own Entra ID identity. Hosted agents support Python and C# only. There is no generally available TypeScript SDK.

On November 17, 2026, unauthorized releases 1.26.1 and 1.26.2 of the Python meta-package reached PyPI with credential-stealing code. For environments that never installed either version, [Microsoft's notice](https://devblogs.microsoft.com/agent-framework/microsoft-agent-framework-repository-update/) recommends pinning `agent-framework==1.26.0` or the exact subpackages you need. The notice does not address the later 1.27.0 release listed above.

#### In production

- Workflows save a checkpoint at the end of each superstep once you add a checkpoint manager, with in-memory, file, or Cosmos DB storage in Python. On Foundry hosted agents, resilient execution (opt-in for stored background responses) restarts the handler from the beginning rather than replaying it, so your code handles idempotency.
- Workflows pause with typed requests and responses, and tools can require approval (`approval_mode="always_require"` in Python). Pending requests are saved in checkpoints. Each hosted agent gets its own Entra ID identity, with roles assigned for the resources it can access.
- Tracing goes to Application Insights on Foundry via OpenTelemetry.

### 9. Google ADK

**Best for:** Google Cloud teams that need Agent Runtime for long-running operations. Check support for the chosen SDK and deployment target.

Google ADK has SDKs for Python, TypeScript, Java, Go, and Kotlin. In ADK 2.0, you can combine code steps and agents in a graph in Python, TypeScript, Go, or Kotlin. Agent Runtime, formerly Agent Engine, provides hosting.

Agent Runtime supports operations lasting up to 7 days. Tool confirmation in TypeScript, Go, and Kotlin remains experimental, and the docs list `DatabaseSessionService` and `VertexAiSessionService` as unsupported for it, so check that before committing.

#### In production

- Resumable runs work in Python and Kotlin. Tools run at least once and may run again after a resume. The 7-day limit tells you how long an Agent Runtime operation can run. It doesn't guarantee that an interrupted tool call will resume without running again. Graph nodes can opt in to retries, which are experimental in TypeScript and Java.
- In Python, Go, and Java, `require_confirmation` gates a tool call (`requireConfirmation` in Kotlin). TypeScript needs a check in the tool itself, and confirmation is experimental in TypeScript, Go, and Kotlin. Agent Gateway enforces policies (generally available for Agent Runtime, Preview on GKE and for Cloud Run inbound traffic, Limited Preview for Cloud Run outbound traffic and for clusters outside Google Cloud). Semantic Governance policies are in preview.
- OpenTelemetry sends traces to Cloud Trace. Google's release notes say tracing is on for new ADK deployments, while the setup guide still shows an enable flag, so verify it for your deployment. Prompt and response capture is opt-in.

### 10. Strands Agents and Amazon Bedrock AgentCore

**Best for:** AWS teams that need per-session isolation and tool-call policy, including teams keeping LangGraph code.

Strands Agents is AWS's open-source agent SDK for Python and TypeScript, with a Rust developer preview. Its docs now call the SDK the Strands Harness SDK, and the package names are unchanged.

AgentCore Runtime hosts any framework, including existing LangGraph code, in a microVM per session.

AgentCore isolates each microVM session and applies Cedar policies only to tool calls that pass through AgentCore Gateway.

The compute is temporary, and a microVM session lasts up to 8 hours. If a reviewer may need longer, save the pending request outside the session.

#### In production

- Sessions last up to 8 hours per lifecycle on microVMs (14 days on Instances), and compute is ephemeral, though session storage keeps files across stop and resume. Strands checkpointing is still experimental. Model calls make up to 6 attempts on throttling errors, and in TypeScript also on network errors.
- Interrupts pause before or inside a tool call, and the caller resumes with a response. A session manager lets the answer arrive in a later session. AgentCore Policy checks each tool call that goes through AgentCore Gateway against Cedar rules. Identity works with Cognito, Okta, Entra, and Auth0.
- Traces go to CloudWatch via OpenTelemetry.

## Keep LangChain or Mastra and fix the gap instead

**Make LangGraph durable.** Add a Postgres checkpointer and a durability mode, set a `RetryPolicy` where a step can safely repeat, and use the human-in-the-loop middleware (approve, edit, reject, or respond) for risky tools.

LangSmith Agent Server adds checkpoint resume after a worker interruption, cron jobs, and auth handlers.

Cloud hosting needs Plus ($39 per seat per month, plus applicable usage charges), and self-hosted deployment requires Enterprise. Tool Gateway (beta, paid plans) can enforce tool policies at the layer above your application code.

**Run LangGraph somewhere else.** Temporal's LangGraph integration and AgentCore Runtime both run existing LangGraph code.

**Make Mastra durable.** Configure Postgres or LibSQL storage before production. Mastra's snapshots page lists LibSQL as the default, but its storage page lists in-memory storage. Setting the store explicitly avoids relying on either default.

Use the Inngest integration for memoized steps, and add `requireApproval` to risky tools.

**Lock down Mastra's server.** Auth is optional in Mastra, and with no auth configured, every route and Studio are public. Fix this before a workflow can call anything production-critical.

**Plan for repeated steps either way.** LangGraph can re-enter a node and Mastra can rerun an interrupted step. Neither framework prevents the external effect of a repeated call. Use a stable idempotency key where the external service supports one.

[Stripe's idempotent requests](https://docs.stripe.com/api/idempotent_requests) are the standard example. Where the service doesn't support one, reconcile the effect before retrying rather than assuming the previous call failed cleanly.

Stay when the workflow is short, its side effects are safe to repeat, and your team already runs LangSmith or the Mastra platform. Consider switching if you need a different place to run the workflow, a different approval process, or tighter limits on which functions the agent can call.

## What the comparison tables don't show

**Durable execution doesn't guarantee exactly-once delivery.** When Temporal replays a workflow, it uses the recorded result of a completed activity rather than running it again. But if a payment service issues a refund and the worker crashes before recording success, a retry can issue a second refund.

If the runtime doesn't retry, you still need to check whether the first refund went through. Reuse a stable idempotency key when the service supports one; otherwise, check the payment record before retrying.

[Stripe's idempotent requests](https://docs.stripe.com/api/idempotent_requests) and the [Amazon Builders' Library guide on making retries safe](https://aws.amazon.com/builders-library/making-retries-safe-with-idempotent-APIs/) are the practical references. The OpenAI Agents SDK docs note directly that approval "does not guarantee exactly-once execution."

**Approval waits end in different places.** A run timeout or expired checkpoint can end a wait. A history cap limits recorded events, not time spent waiting.

An idle compute session, like AgentCore's 8-hour microVM lifecycle, can stop while an approval survives in persistent storage.

Before relying on a long wait, check whether the request survives a worker shutdown and whether it can expire before someone responds.

**Pricing units don't line up.** Actions, executions, checkpoints, vCPU-hours, and seats measure different things. Inngest counts a run and each of its steps as separate executions.

DBOS Conductor counts each workflow and each step as a checkpoint. Temporal Cloud bills per action, plus storage. Price the same workload on each platform before comparing monthly totals.

**Names and versions move fast.** LangSmith Deployment is now LangSmith Agent Server. Agent Engine is now Agent Runtime. The Strands SDK is now called the Strands Harness SDK in its docs.

The OpenAI Agents SDK is still pre-1.0, and its docs warn that a newer SDK can write `RunState` checkpoints that older workers can't resume. Upgrade the workers that read checkpoints before those that write them.

## What else to know about LangChain alternatives

### Is LangChain still popular?

By downloads, yes. [pypistats](https://pypistats.org/packages/langchain) showed about 162 million downloads of langchain and [64 million of langgraph](https://pypistats.org/packages/langgraph) in the 30 days ending December 9, 2026, and [@mastra/core](https://www.npmjs.com/package/@mastra/core) had about 15.2 million npm downloads from November 10 to December 9, 2026. These are package downloads, not unique installs, developers, or active projects. CI pipelines and dependency resolution can inflate download counts, while package caches can hide installs from the totals.

### What are some open source alternatives to LangChain?

Most of the libraries in this comparison are open source. Pydantic AI, the OpenAI Agents SDK, CrewAI, Microsoft Agent Framework, DBOS, and Temporal use MIT.

Google ADK and Strands use Apache 2.0, and Mastra's core uses Apache 2.0 except for enterprise directories under `ee/` that carry a separate license. LangGraph's Agent Server and the iii engine and CLI are source-available under Elastic License 2.0. It allows use, modification, and redistribution. It does not allow you to offer a hosted or managed service that gives third parties access to a substantial set of the software's features.

iii's SDKs and the workers in iii-hq/workers use Apache 2.0. The Inngest server uses SSPL with a future Apache 2.0 license, distinct from its SDK license, which is Apache 2.0. Verify the specific component you're using against its package license field on PyPI, npm, or NuGet, or against the repository's LICENSE file when the registry field is empty, as it is for CrewAI on PyPI (its GitHub license is MIT).

### Do any LangChain alternatives prevent an agent from calling functions it shouldn't?

Several do, at different layers. A new iii send without a profile or policy allows no tools. Namespace grants apply only to connections routed through rbac-proxy.

AgentCore enforces Cedar policies on calls through AgentCore Gateway. LangGraph's Tool Gateway (beta, paid plans) enforces policies above application code. Temporal and DBOS scope access at the namespace and function level respectively.

### Can existing LangChain, LangGraph, or Mastra code run inside iii?

Yes. Existing LangChain or Mastra code can run as an iii worker or call iii functions through the mcp-server worker. This means you can migrate incrementally rather than rewriting everything at once.

### What does "durable execution" actually mean for agent workflows?

Durable execution means a workflow can resume from a known point after a crash or deploy, rather than starting over.

Temporal replays recorded event history. DBOS resumes from the last completed step checkpointed in Postgres. Inngest skips memoized steps. None of these approaches guarantees exactly-once delivery.

If a refund goes through before the workflow records success, a retry can issue it again. Reuse the same idempotency key when the payment service supports one; otherwise, check the payment record first.

### How do pricing models differ across these tools?

Pricing units are not interchangeable across tools. Inngest counts a run and each of its steps as separate executions. DBOS Conductor counts each workflow and each step as a checkpoint.

Temporal Cloud bills per action, plus storage. Cloud runtimes like Agent Runtime and AgentCore bill per vCPU-hour and memory-hour. Price your own workload in each tool's units before comparing monthly costs.

### Is DSPy better than LangChain?

In DSPy, you describe tasks as signatures and optimize the resulting Python programs. That solves a different problem from checkpointing a workflow or waiting for approval. A Python step in a LangChain workflow can call a DSPy program if you need both. See [DSPy](https://dspy.ai/) for more detail.

## Where iii fits

[iii](https://iii.dev/) is the product behind this comparison. Our AI Agent Harness is part of the backend you build. It can call functions your services register in any of the 4 supported languages, but each agent's allow and deny lists limit which functions it can use.

You can hold calls for approval and set namespace grants for connections routed through rbac-proxy.

The ADE traces calls across instrumented workers without a separate observability product. iii is pre-1.0, so SDKs may change, and you manage hosting, upgrades, and backups.
