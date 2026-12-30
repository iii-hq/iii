---
title: 'MCP vs CLI vs functions: 3 ways to give AI agents tools'
titleLines: ['MCP vs CLI vs functions:', '3 ways to give AI agents tools']
seoTitle: 'MCP vs CLI vs Functions: 3 Ways to Give AI Agents Tools'
description: 'How should an AI agent comment on a GitHub issue? Compare MCP, CLI tools, and iii functions by token usage, credentials, approvals, and tracing.'
pubDate: 2027-01-04
tags: ['agents', 'comparison', 'mcp', 'cli', 'functions', 'harness']
ogImage: ../../assets/blog/mcp-vs-cli-vs-functions/og.png
faq:
  - q: 'Is MCP better than an API?'
    a: 'MCP and APIs do different jobs. An API is how a service exposes its capabilities over HTTP or another transport. MCP gives clients a standard way to discover and call tools. Those tools often call an API in turn. Use MCP when agents in several clients need the same tools. If you control a single agent and its integrations, you can call the API directly to avoid an extra layer.'
  - q: 'Is MCP the same as function calling?'
    a: 'Function calling lets a model request an operation with structured arguments, and the application decides whether and how to execute it. MCP lets a client discover and call tools on a server over a standard protocol. Your application can act as the MCP client, or a model provider can host that client for you. You can use both: the model requests a function call, and the MCP client sends a tools/call request to the server.'
  - q: 'What is the difference between MCP and an AI agent?'
    a: 'An AI agent uses a model to decide what to do next, calls tools, and uses the results to plan the next step. MCP is a protocol the agent can use to access tools. In the same session, it can run CLIs through a shell, call MCP tools through a client, and use registered functions through a harness. For more on coordinating tools across agents, see Multi-Agent Orchestration: How It Works and Key Patterns.'
---

![MCP vs CLI vs functions, 3 ways to give AI agents tools: the same GitHub comment as a gh issue comment command, an add_issue_comment MCP tool, and a github::issue::comment function.](../../assets/blog/mcp-vs-cli-vs-functions/banner.png)

An agent needs to comment on a GitHub issue. You have 3 options: run the GitHub CLI (`gh`) in a shell, connect to GitHub's Model Context Protocol (MCP) server, or call the function your application already uses to post comments. Your choice affects what the model sees before its first call, where the GitHub token is stored, and how you trace a comment posted to the wrong issue.

The iii harness is part of the system you're building. Your agent runs as a worker, and its tools are the same registered functions you can call from your application, your terminal, or an authorized service. You can limit which functions the agent calls in each session and trace those calls end to end across workers.

If you already use an MCP client, there's a 4th option: expose the same iii functions through mcp-server.

| Component | Version checked | Source |
| --- | --- | --- |
| GitHub CLI (`gh`) | 2.108.0 is current; commands below were run on 2.106.1 | [cli/cli releases](https://github.com/cli/cli/releases) |
| GitHub MCP Server | v2.4.1 is the latest tagged release; the hosted endpoint is built separately and doesn't report a tag | [github/github-mcp-server](https://github.com/github/github-mcp-server) |
| MCP specification | 2026-07-28 | [modelcontextprotocol.io](https://modelcontextprotocol.io/specification/2026-07-28) |
| Claude Code | 2.1.345 | local install |
| iii docs / engine | Documentation: 0.28.x. Local checks: CLI 0.27.1 and SDK 0.28.0. | [iii docs](https://iii.dev/docs) |
| Workers (registry) | harness 1.23.4, ade 1.16.3, github 0.6.3, approval-gate 1.2.2, rbac-proxy 1.1.12, mcp-server 0.7.5, mcp-client 0.2.5 | [workers.iii.dev](https://workers.iii.dev) |

## Which one to use, by situation

| If you | Pick | Why |
| --- | --- | --- |
| Have a CLI the model already knows and an agent that runs in a sandboxed local shell | CLI tools | The shell tool is already available. Ask `gh` for the JSON fields you need instead of the full output. |
| Need the same tools in several agent clients, or run an agent with no shell | An MCP server | Compatible clients discover the same server tools without installing a command-line client. |
| Publish tools that other teams' or customers' agents will call | An MCP server | Compatible clients use the same interface. You decide how callers sign in and what each can do. |
| Are building an application where agents and your code run the same operations | iii functions | Your agent and application call the same registered function. You can trace each call across workers. |
| Need to limit access to the same tools by agent, team, or role | iii functions | The iii harness denies calls by default. Set a function allow list for each send (`options.functions.allow`). An agent profile can restrict it further with `functions_policy`. Use approval-gate to hold calls for review and rbac-proxy to control access through external gateways. |
| Already rely on MCP servers, CLIs, or MCP clients such as Claude Code | iii functions alongside them | mcp-client registers MCP tools as `mcp::<server>::<tool>` functions, the github worker wraps `gh`, and mcp-server exposes your functions to MCP clients. |

For the GitHub task, a familiar CLI lets the agent post a comment from a sandboxed shell without looking up a tool schema first. MCP lets several clients use the same tool, even if they don't have a shell. Register the operation as an iii function if you want to reuse your application's code and trace the call across workers. You still need to decide how callers sign in.

Loading tool definitions on demand saves context before the first call, especially when the client has many tools. Claude Code does this by default on supported models (see [Where the token usage comes from](#where-the-token-usage-comes-from)).

## How an agent calls a tool, whatever the interface

For client-side tools, the model requests the call and your application runs it. [Anthropic's documentation](https://platform.claude.com/docs/en/agents-and-tools/tool-use/how-tool-use-works) shows how this works with Claude. The application sends its request and tool definitions.

Claude responds with `stop_reason: "tool_use"` and 1 or more `tool_use` blocks. The application runs each requested tool and returns `tool_result` blocks. The loop repeats while `stop_reason` is `"tool_use"`.

To compare the interfaces, ask 5 questions:

1. **Finding tools.** How does the agent find out which tools it can call?
2. **Describing inputs.** How does the model know what arguments to supply?
3. **Credentials.** Where does the authentication token live, and what can read it?
4. **Running the call.** What happens between the model's request and the moment the tool runs?
5. **Evidence.** How do you verify what the tool changed?

Tool definitions take up space in the model's context window. In its November 2025 post, [Introducing advanced tool use on the Claude Developer Platform](https://www.anthropic.com/engineering/advanced-tool-use), Anthropic described a setup with 5 servers (GitHub, Slack, Sentry, Grafana, and Splunk).

The definitions for 58 tools used about 55,000 tokens before the conversation started. Loading definitions on demand reduces that initial cost. A shell doesn't need a separate schema for each command, but the shell tool definition, help text, and command output still use tokens.

The diagram shows the 3 primary routes from the model to GitHub and the 4th bridge route.

<figure>
  <img src="../../assets/blog/mcp-vs-cli-vs-functions/routes.png" alt="Four routes from the model to the GitHub API. Route 1: the Bash tool opens a shell in Claude Code, which runs gh. Route 2: tools/call goes through the MCP client in Claude Code to GitHub's hosted MCP server. Route 3: agent_call goes through the iii harness to the github worker. Route 4: iii_call goes through mcp-server, a gateway behind rbac-proxy, to the same github worker." width="2460" height="1140" />
  <figcaption>The 3 primary routes and the bridge. Routes 3 and 4 reach GitHub through the same github worker.</figcaption>
</figure>

The github worker shells out to `gh`, so routes 3 and 4 also use the GitHub CLI. What changes is who holds the token, who authorizes the call, and where you can review it.

## 3 ways to give an agent tools

### CLI tools

The agent runs a command such as `gh issue list --state open --label bug --json number,title,createdAt,comments` and reads the selected JSON fields. No separate server or registry is required beyond the shell tool and the installed binary.

```bash
# Oldest open bug with no comments, return only that issue
gh issue list \
  --state open \
  --label bug \
  --limit 1000 \
  --json number,title,createdAt,comments \
  --jq '[.[] | select(.comments | length == 0)] | sort_by(.createdAt) | .[0]'
```

**How the CLI works.** The model may know the command from training. If not, the agent can check `gh --help` or the help for a subcommand. Command flags describe the inputs. There's no shared JSON Schema. `gh` reads `GH_TOKEN` from the shell environment or uses a stored login. The shell runs the command and returns text or the JSON fields you request. What you can review afterward depends on Claude Code's session logging.

**Limitation.** The sandbox and shell permissions limit what the agent can run. Any process that inherits the token's environment variable can read it. `gh` also has broad entry points: `gh api` reaches any REST or GraphQL endpoint the token is scoped for, and `gh extension` runs third-party code. For a task like posting an issue comment, limit the agent to a narrower command such as `gh issue comment`.

**Best for:** Local coding and operations tasks when the agent already has a sandboxed shell, knows the CLI, and doesn't need to share tools across clients.

### MCP servers

A server lists its tools with JSON Schema inputs through `tools/list`, and a compatible client calls them through `tools/call` over a transport both sides support, such as stdio or Streamable HTTP. The agent doesn't need a shell.

```jsonc
// Abbreviated tools/list entry from GitHub's MCP server (issues toolset)
{
  "name": "add_issue_comment",
  "description": "Add a comment and/or reaction to a specific issue or issue comment in a GitHub repository. ...",
  "inputSchema": {
    "type": "object",
    "properties": {
      "owner": { "type": "string", "description": "Repository owner" },
      "repo": { "type": "string", "description": "Repository name" },
      "issue_number": { "type": "number", "description": "Issue or pull request number to comment on or react to." },
      "body": { "type": "string", "description": "Comment content. Required unless reaction is provided." }
    },
    "required": ["owner", "repo", "issue_number"]
  },
  "annotations": { "readOnlyHint": false }
}
```

**How MCP works.** Discovery uses `tools/list`. Under the 2026-07-28 revision, list results carry `ttlMs` and `cacheScope` caching hints. Clients can opt in to change notifications through `subscriptions/listen`. Inputs are described by `inputSchema`, with an optional `outputSchema`.

Stdio servers often read credentials from the environment. HTTP servers can use OAuth or other authentication methods. GitHub's hosted server accepts OAuth or a personal access token. [Claude Code's documentation](https://code.claude.com/docs/en/mcp) shows how to send the token in an `Authorization: Bearer` header stored in Claude Code's MCP configuration.

The client calls `tools/call` and receives the result. Available logs depend on what the client and server each record. The 2026-07-28 specification documents conventions for propagating OpenTelemetry trace context (`traceparent`, `tracestate`, `baggage`) in `_meta`, but it doesn't specify where to store traces.

**Limitation.** Tool definitions take up context unless the client defers them. Claude Code does this by default on supported models. Annotations such as `readOnlyHint` describe what the server intends to do, but [the MCP specification](https://modelcontextprotocol.io/specification/2026-07-28/server/tools) says clients **MUST** consider annotations untrusted unless they come from trusted servers.

The 2026-07-28 revision removed protocol-level sessions and the `initialize` handshake. Check which protocol revision your client and server negotiate before relying on session state.

**Best for:** Teams that need the same tools in several clients, run hosted agents without a shell, or require each user to sign in through OAuth or a similar flow.

### iii functions

A worker is a process connected to the iii engine. Once it registers a function by ID, your application, its agent, the iii CLI, and authorized external services can all call that function. MCP clients can reach it through a compatible gateway. That's what we mean when we say "In iii an agent is a worker" and "An agent's tools are functions."

```typescript
// A function you register yourself. The github worker already ships
// github::issue::comment, so this example uses its own namespace.
import { registerWorker } from "iii-sdk";
import { Octokit } from "@octokit/rest";

const worker = registerWorker(process.env.III_URL!);
const octokit = new Octokit({ auth: process.env.GITHUB_TOKEN });

worker.registerFunction(
  "issues::comment",
  async (payload: {
    owner: string;
    repo: string;
    issue_number: number;
    body: string;
  }) => {
    // This worker holds the credential; the payload does not carry a token.
    const { data } = await octokit.issues.createComment(payload);
    return { id: data.id, html_url: data.html_url };
  },
  {
    description: "Post a comment on a GitHub issue",
    request_format: {
      type: "object",
      properties: {
        owner: { type: "string" },
        repo: { type: "string" },
        issue_number: { type: "integer" },
        body: { type: "string" },
      },
      required: ["owner", "repo", "issue_number", "body"],
    },
    response_format: {
      type: "object",
      properties: {
        id: { type: "integer" },
        html_url: { type: "string" },
      },
    },
  }
);
```

**How the iii harness works.** The registry lists available functions (`engine::functions::list`), and `iii call <function-id> --help` queries the running engine for the function's description and request schema. Inputs are described by the `request_format` schema attached at registration, and `response_format` describes the return value. The iii harness exposes tools in 2 modes.

By default, the model sees 1 generic `agent_call` tool. The model supplies a function ID and a payload. It can look up the function's contract through `engine::functions::info` before the first call. In native mode, the model gets 1 tool schema per allowed function. The iii harness routes calls through the engine.

If you install approval-gate, it can hold a call for review before dispatch. The github worker's checked-in policy lets read functions such as `github::issue::list` run without approval and leaves mutations, including `github::issue::comment`, at `needs_approval`. In the ADE, open Traces to see the spans for each call.

Each conversation in Chat links to its traces. To export spans over OTLP, use the iii-observability worker.

**Limitation.** Request and response schemas describe the function's contract. You can see them in the ADE, in `iii call --help`, and in the tool description the model receives.

The engine doesn't validate payloads against those schemas at runtime, so each function needs to check its inputs. iii is pre-1.0, so SDKs may change.

**Best for:** Teams that need agents, application code, and operators to call the same functions, with per-session allow lists and end-to-end traces across workers.

## How the 3 compare

| Point | CLI tools | MCP servers | iii functions |
| --- | --- | --- | --- |
| Finding tools | Training data and `--help` | `tools/list`, with change notifications via `subscriptions/listen` when the client opts in | Live registry (`engine::functions::list`), `iii call <id> --help`, and search |
| Describing inputs | Command-specific flags with no shared tool schema | `inputSchema`, optional `outputSchema` | Request and response schemas, not enforced at runtime |
| Credentials | Shell environment or stored login | Stdio: often environment credentials. HTTP: OAuth or a token header | The hosting worker, or `secret://` references resolved through the secrets worker |
| Running the call | A command the agent writes | `tools/call` to 1 server | `agent_call` (or a native tool) through the harness, an SDK call, or `iii call`; MCP clients use the gateway |
| Evidence | Terminal transcript | Available client or server logs; 2026-07-28 documents trace propagation, not trace storage | End-to-end traces across workers, OTLP export |

**Credentials.** In the CLI route, `gh` reads the token from the shell environment or its stored login, so what can read it depends on the sandbox. In the bearer token example, Claude Code stores the header in its MCP configuration and sends it with each request to GitHub's hosted endpoint.

In the iii routes, the github worker resolves the token from a `secret://NAME` reference (kept in the secrets worker and out of the configuration entry), from its own environment, or from `gh auth login` on the host.

The agent calls the function by ID without including the token in the payload. A secret reference keeps the token out of the configuration, but not out of `gh`. A caller with permission to use `github::exec` can still run `gh auth token`. Keep `github::exec` and `github::api` out of the allow list unless you scope them explicitly.

**Invocation and errors.** The MCP specification distinguishes `isError: true` in a tool result (a tool that ran but reported failure) from JSON-RPC protocol errors. An unknown tool name is a JSON-RPC error with code `-32602` (invalid params), not `-32601`. Record both separately when you test.

**What you can see afterward.** The CLI leaves a terminal transcript. With MCP, you can review what the client logged during the session. We didn't test whether GitHub exposes server-side logs for its hosted endpoint.

For iii harness calls, open Traces in the ADE to inspect the spans. The approval-gate worker doesn't keep a history of resolved approvals. To review those decisions, check the transcript's `function_result` and the `approval::on-pending-resolved` calls.

A span shows that the harness dispatched the call. To verify that the comment appeared on the right issue, open the URL the call returned.

## Where the token usage comes from

The provider's input token count includes the system prompt, prior turns, tool definitions, and tool results. To isolate schema overhead, compare otherwise identical requests with and without tool definitions loaded.

What the model sees before its first call differs by route:

- **CLI.** Claude Code's built-in tools, including the shell tool, plus any `--help` output the agent reads.
- **MCP.** On the Anthropic API, Claude Code uses tool search by default with Claude Opus 4, Sonnet 4, Haiku 4.5, and later models. At session start, it loads only MCP tool names and server instructions. Claude fetches definitions as it searches. On earlier models or with tool search off, all MCP tool definitions load up front. See [Claude Code's MCP documentation](https://code.claude.com/docs/en/mcp#scale-with-mcp-tool-search).
- **iii harness.** By default, the model sees 1 generic `agent_call` schema regardless of how many functions are allowed. With `expose: native`, it sees 1 schema per allowed function.
- **iii through mcp-server.** The gateway's 12 tools (`iii_call`, `iii_observe`, `iii_status` and others) let the client access functions without loading a separate tool per function. Claude Code can defer their definitions in the same way.

Tool result size varies too. `gh issue list --json number,title,createdAt,comments` returns only the fields you request. An MCP tool can return text or structured content. An iii function chooses which fields to return, and `response_format` documents the intended shape without enforcing it.

In its November 2025 [tool search example](https://www.anthropic.com/engineering/advanced-tool-use), Anthropic reported using about 77,000 tokens before work began, including roughly 72,000 for 50+ MCP tool definitions. Loading only the search tool up front and fetching 3 to 5 relevant tools on demand brought total usage to about 8,700 tokens.

Anthropic described this as an 85% reduction. Its [code execution with MCP](https://www.anthropic.com/engineering/code-execution-with-mcp) post reported a drop from 150,000 tokens to 2,000 (98.7%) in a different workflow. The agent ran code to explore tools as files and loaded only the definitions it needed. Neither example measured the 3 routes compared here.

For a full coding-agent run with token counts and costs, see [Coding Agent Cost: What Can You Build for $1?](https://iii.dev/blog/coding-agent-cost/)

## What this comparison can't tell you

**This isn't a benchmark.** We compared the routes using documentation and source code, not head-to-head trials. The number of tools, the model, and the context length can all affect token usage and call counts. Measure both on your workload before choosing a route based on cost.

**Client settings affect token usage.** Claude Code defers tool definitions by default on supported models, so it may use fewer tokens up front than a client that loads every definition. We didn't isolate the effect of each setting. To do that, vary the enabled toolsets, tool search, and output limits separately.

**Check protocol versions.** The MCP specification revision of 2026-07-28 removed protocol-level sessions and the `initialize` handshake. The iii mcp-server worker (0.7.5) uses MCP 2025-06-18 over Streamable HTTP. It buffers `iii_observe` observations in the client's MCP session. When you test the bridge, record which protocol revision the client and server negotiate. GitHub's hosted endpoint is built from the GitHub MCP Server codebase with an internal wrapper, so a tagged release such as v2.4.1 doesn't identify the hosted build.

**Annotations are hints.** A server's `readOnlyHint` tells you what the server intends, and the specification says clients must treat annotations as untrusted unless they come from trusted servers. Use allow lists and approvals to control what can run.

## How iii functions work with your MCP servers and CLIs

To use an existing MCP server in iii, connect it through mcp-client over Streamable HTTP or stdio. The worker registers the server's tools, resources, and prompts as iii functions named `mcp::<server>::<tool>`.

An operator must approve each server entry (`mcp-client::servers::approve`) before mcp-client connects or reads credentials. Agents cannot call `mcp-client::*`, so they can't approve their own entries.

Approving a server lets mcp-client connect. The iii harness session policy separately controls which imported functions the agent can call and which calls need approval.

Use mcp-server to make registered iii functions available to Claude Code, Codex, OpenCode, Cursor, and other MCP clients. It exposes 12 gateway tools. `iii_call` calls any function by ID, `iii_observe` observes a function, and `iii_secret_store` stores a credential in the secrets vault and returns a `secret://` reference.

By default, mcp-server refuses to start unless it runs behind rbac-proxy, which decides what those clients may call and observe. Setting `III_MCP_DANGEROUSLY_RUN_WITHOUT_RBAC=true` skips that check for local development, and then every MCP client can call every function on the engine. These rules apply to the mcp-server instance and its proxy, not to individual iii harness sessions.

The github worker wraps `gh` commands as typed functions. For issue triage, start with `github::issue::list`, `github::issue::view` and `github::issue::comment` rather than a general-purpose command. `github::exec` runs any `gh` command and `github::api` can reach any GitHub REST endpoint the token permits. The worker's policy marks both as `needs_approval` because they cover a much wider range of operations.

In the iii harness, the session's allow list limits which functions the agent can call. If installed, approval-gate can hold an allowed call for review before the harness dispatches it.

Calls through the MCP gateway go through rbac-proxy instead. The harness allow list and approval-gate hook don't apply there. If Claude Code prompts you for permission, your answer and the proxy's decision are separate checks.

Start with the [iii install guide](https://iii.dev/docs/install). Give your agent access to a function you already use, then follow the call on the Traces screen in the ADE.

## Run the comparison yourself

Use this procedure to compare the 3 routes and the MCP bridge in your own repository.

- **Task.** Seed open issues labeled `bug` in a test repository. Ask the agent to find the oldest open issue with that label and no comments. Use the creation date to determine which issue is oldest. Have the agent post exactly 1 comment asking for steps to reproduce the bug and return the comment URL. Reset the issues to the same starting state before each trial.
- **Success.** Exactly 1 new comment lands on the expected issue.
- **Routes.** `gh` in Claude Code; GitHub's hosted MCP endpoint in Claude Code; the iii harness with the github worker; and Claude Code calling the same iii functions through mcp-server. Routes 1, 2, and 4 use the same client.
- **Controls.** Use the same model ID, prompt, and reasoning setting for every route. Give each trial a fresh session, rotate the order of the routes, and keep failed runs in the results. Use a fine-grained token scoped to the test repository only.
- **Approvals.** Pause before posting the comment wherever the route supports it. Use Claude Code's permission prompt for routes 1 and 2 and approval-gate for route 3. For route 4, record Claude Code's prompt and the rbac-proxy decision separately.
- **Record.** Compare input token counts with and without tool definitions before the first call. For each run, log the provider's token counts, total and failed calls, approval prompts, where the token was stored, and whether Claude Code's tool search was on. Record the versions you used for the components listed above.

## What else to know about MCP, CLIs and functions

### Is MCP better than an API?

MCP and APIs do different jobs. An API is how a service exposes its capabilities over HTTP or another transport. MCP gives clients a standard way to discover and call tools. Those tools often call an API in turn. Use MCP when agents in several clients need the same tools. If you control a single agent and its integrations, you can call the API directly to avoid an extra layer.

### Is MCP the same as function calling?

Function calling lets a model request an operation with structured arguments, and the application decides whether and how to execute it. MCP lets a client discover and call tools on a server over a standard protocol. Your application can act as the MCP client, or a model provider can host that client for you. You can use both: the model requests a function call, and the MCP client sends a `tools/call` request to the server.

### What is the difference between MCP and an AI agent?

An AI agent uses a model to decide what to do next, calls tools, and uses the results to plan the next step. MCP is a protocol the agent can use to access tools. In the same session, it can run CLIs through a shell, call MCP tools through a client, and use registered functions through a harness. For more on coordinating tools across agents, see [Multi-Agent Orchestration: How It Works and Key Patterns](https://iii.dev/blog/multi-agent-orchestration/).
