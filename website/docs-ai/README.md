# iii-docs-ai

The backend of "Ask iii", the AI chat of the iii docs. It is an iii worker: it registers
`docs::ask` and routes `POST /docs-ai/ask` to it by observing the http worker's `http::on-request`.
Each question is answered by Claude from excerpts of the docs and of the
[worker registry](https://iii.dev/registry), found with BM25 search over the docs chunk index that
the website build writes and the registry's worker briefs.

```
browser ──POST /docs-ai/ask──▶ http worker ──▶ engine ──▶ docs::ask (this worker)
                                                            │ 1. validate the body
                                                            │ 2. BM25 search of /docs/_ai/<version>.json (Orama)
                                                            │    + iii.dev/registry worker briefs (latest, next)
                                                            │ 3. Claude, streamed (Anthropic SDK)
browser ◀──── text/event-stream: sources, delta…, done ─────┘
```

## Run it locally

1. **Put your key in `.env`** (git-ignored, never commit it):

   ```bash
   cd website/docs-ai
   cp .env.example .env      # then set ANTHROPIC_API_KEY=sk-ant-...
   ```

2. **Start an engine with the http worker** (its own ports, 49474 and 3474, so it never clashes with other iii
   projects on the machine). The SDK must be built once: `pnpm turbo run build --filter=iii-sdk`.

   ```bash
   cd dev && iii compose --up    # from website/docs-ai (step 1)
   ```

3. **Start this worker** (reads `.env`), from another terminal at the repository root:

   ```bash
   pnpm --filter iii-docs-ai dev
   ```

4. **Point the docs at it**: in `website/.env.local` set
   `NEXT_PUBLIC_DOCS_AI_URL=http://127.0.0.1:3474/docs-ai/ask`, then restart `pnpm dev:website`.

To try it without the website: `curl -N -X POST http://127.0.0.1:3474/docs-ai/ask -H 'Content-Type: text/plain'
-H 'Origin: http://localhost:3100' --data '{"question":"How do I register a function?","version":"latest"}'`.

`III_NAMESPACE` must match the compose project's `namespace` (`docsai`).

## Providers

`DOCS_AI_PROVIDER=anthropic` (default) uses Claude through the Anthropic SDK: `ANTHROPIC_API_KEY`, model
`claude-opus-5-5` unless `DOCS_AI_MODEL` names another, effort `low`, refusal fallbacks on.

`DOCS_AI_PROVIDER=openai` uses any OpenAI-compatible chat completions API: set `DOCS_AI_OPENAI_BASE_URL` (for
example `https://api.openai.com/v1`, `https://openrouter.ai/api/v1`, `http://localhost:11434/v1` for Ollama),
`DOCS_AI_OPENAI_API_KEY` and `DOCS_AI_MODEL`. Same prompt, same excerpts, same guards.

## Guardrails

The assistant answers questions about iii from the docs, and nothing else. In order:

| Layer | What it stops | Where |
| --- | --- | --- |
| Origin, size and shape checks | other sites calling it, oversized or malformed bodies | `http.ts`, `request.ts` |
| Rate and daily limits | abuse and runaway spend: 10/min and 100/day per client, 5000/day in total (all set in `.env`). The client is the `X-Forwarded-For` entry the trusted proxy wrote (`DOCS_AI_TRUSTED_PROXY_HOPS`), not one the caller can set. The 5000/day total is the hard ceiling on spend | `http.ts` |
| Relevance pre-gate | a question nothing in the docs matches ("capital of France", "tell me a joke") never reaches a model. A question scoped to the reader's page (`page` set) skips this gate, since its context is that page, so the gate is not a spend guard on its own: the daily limits are | `ask.ts` (`DOCS_AI_MIN_SCORE`) |
| Body size | the request body is read chunk by chunk and dropped past 256 KiB, never buffered whole | `ask.ts` (`readCapped`) |
| Grounding | the model sees only the matched docs sections and must answer from them, citing each claim | `prompt.ts` |
| Verdict markers | off-topic, jailbreak and "not in the docs" questions: the model opens with a marker and the worker replaces the whole reply with a fixed message, so no model-written text reaches the reader on a refusal | `guard.ts` |
| Signed history | forged "assistant said ..." turns: every answer is HMAC-signed, unsigned assistant turns are dropped | `guard.ts` |
| No tools | the model has no tools, network, files or code execution: it can only write text | `model.ts`, `model-openai.ts` |
| Safe rendering | the panel escapes all HTML in answers and only links to `/docs`, iii.dev and the iii GitHub org | `website/components/docs/ask-panel.tsx` |

The key stays on the server: the browser only knows the endpoint URL. Set `DOCS_AI_HISTORY_SECRET` in production so
signatures survive restarts. Run it behind the CDN, and set `DOCS_AI_TRUSTED_PROXY_HOPS` to the number of proxies
that append to `X-Forwarded-For` before the http worker (CloudFront alone: `1`; CloudFront then an ingress that
appends too: `2`), so the per-client limits key on the address the CDN saw.

## API

`POST /docs-ai/ask`. The body is JSON; send it as `Content-Type: text/plain` so a browser makes no
CORS preflight (it is parsed as JSON whatever the content type).

```ts
{
  question: string            // 1-2000 characters
  version: string             // 'latest' | 'next' | '0-26-0' ...: names <version>.json
  page?: string               // '/docs/next/using-iii/workers': the reader's page, its sections rank higher
  language?: 'typescript' | 'python' | 'rust' | 'go'
  history?: { role: 'user' | 'assistant'; content: string }[]  // at most 10 turns
}
```

Streaming (the default): `200`, `Content-Type: text/event-stream`, one `data: <json>` event each:

```
data: {"type":"sources","sources":[{"url":"/docs/next/using-iii/workers#register-a-function","title":"Workers","section":"Register a function"}]}
data: {"type":"delta","text":"Register it with "}
data: {"type":"delta","text":"`registerFunction` [1]."}
data: {"type":"done"}
```

The answer cites sources as `[1]`, `[2]`, numbered in the order of the `sources` event. A failure
after the stream started ends it with `{"type":"error","message":"..."}` (a message safe to show).

Buffered (`DOCS_AI_STREAM=false`, or an http worker that passes no response stream): `200`,
`Content-Type: application/json`, `{ "answer": string, "sources": [...] }`.

Errors before an answer starts are JSON `{ "error": string }`: `400` invalid body, `403` an `Origin`
that is not allowed, `404` no index for `version`, `429` rate limit, `503` the index could not be
loaded; in buffered mode, `502` when the model fails.

Every response carries `Access-Control-Allow-Origin`: the request's `Origin` when it is allowed. The
http worker's own `cors` settings apply on top and answer preflights, so keep its
`cors.allowed_origins` in line with `DOCS_AI_ALLOWED_ORIGINS` (with its default CORS settings it
sends `*`).

## Alerts

The worker tells the team when Ask iii stops answering, or is about to, for a reason only a person can fix. It
posts to the Slack incoming webhook in `DOCS_AI_ALERT_SLACK_WEBHOOK_URL` and always writes `[docs-ai] ALERT ...`
to the log (`src/alert.ts`, `src/key-check.ts`):

| When | Alert |
| --- | --- |
| The provider rejects the key (HTTP 401: invalid, disabled or expired) | `key-rejected` |
| The provider refuses for credit (402), or a 403 that names a limit or budget | `out-of-credit` |
| OpenRouter only, at start and then daily (`GET /api/v1/key`): 20% or less of the key's spend limit left | `limit-low` |
| OpenRouter only, the same check: the key expires within 30, 14, 7, 3 or 1 days (once per step) | `key-expiring` |

Each kind is sent at most once per `DOCS_AI_ALERT_COOLDOWN_MS` (an hour), so an outage posts one message, not one
per question. Rate limits (429), provider outages and a moderation flag on one reader's question do not alert. An
alert never changes what the reader sees.

## Environment

| Variable                        | Default                                   | Meaning                                                                                            |
| ------------------------------- | ----------------------------------------- | -------------------------------------------------------------------------------------------------- |
| `III_URL`                       | `ws://localhost:49134`                    | Engine WebSocket URL                                                                               |
| `III_NAMESPACE`                 | (none)                                    | Namespace to register in, read by iii-sdk: the namespace of the http worker                        |
| `ANTHROPIC_API_KEY`             | (none)                                    | Anthropic API key                                                                                  |
| `DOCS_AI_PROVIDER`              | `anthropic`                               | `anthropic` (Claude) or `openai` (any OpenAI-compatible chat completions API)                      |
| `DOCS_AI_MODEL`                 | `claude-opus-5-5` (anthropic)             | Model id; required for `openai`                                                                    |
| `DOCS_AI_OPENAI_BASE_URL`       | `https://api.openai.com/v1`               | Base URL of the OpenAI-compatible API                                                              |
| `DOCS_AI_OPENAI_API_KEY`        | (none)                                    | Key for the OpenAI-compatible API                                                                  |
| `DOCS_AI_EFFORT`                | `low`                                     | `output_config.effort`: `low`, `medium`, `high`, `xhigh`, `max`                                    |
| `DOCS_AI_MAX_TOKENS`            | `6000`                                    | Output-token cap per answer                                                                        |
| `DOCS_AI_FALLBACKS`             | `true`                                    | Send `fallbacks: "default"` (server-side refusal fallback); set `false` for a model without it     |
| `DOCS_AI_ALLOWED_ORIGINS`       | `http://localhost:3100,https://iii.dev`   | Comma-separated origins echoed in `Access-Control-Allow-Origin`; `*` allows any                    |
| `DOCS_AI_INDEX_BASE`            | `../public/docs/_ai`                      | Directory (relative to this folder) or `https://` base URL holding `<version>.json`                |
| `DOCS_AI_INDEX_TTL_MS`          | `600000`                                  | How long a loaded index is cached before it is loaded again (`0`: forever)                         |
| `DOCS_AI_REGISTRY_BASE`         | `https://iii.dev/registry`                | Worker registry whose `llms.txt` and worker briefs are searched with the Latest and Next docs; `off` turns it off |
| `DOCS_AI_REGISTRY_TTL_MS`       | `3600000`                                 | How long the registry briefs are kept before they are loaded again, in the background (`0`: forever) |
| `DOCS_AI_CONTEXT_TOKENS`        | `6000`                                    | Approximate token budget for the excerpts of one question                                          |
| `DOCS_AI_MAX_CHUNKS`            | `8`                                       | Most excerpts per question                                                                         |
| `DOCS_AI_STREAM`                | `true`                                    | Stream SSE; `false` answers with one JSON response                                                 |
| `DOCS_AI_RATE_LIMIT_PER_MINUTE` | `10`                                      | Questions per client IP (see `DOCS_AI_TRUSTED_PROXY_HOPS`) per minute, per instance; `0` turns it off |
| `DOCS_AI_DAILY_LIMIT_PER_CLIENT`| `100`                                     | Questions per client IP per UTC day; `0` turns it off                                              |
| `DOCS_AI_DAILY_LIMIT_TOTAL`     | `5000`                                    | Questions for everyone together per UTC day: a ceiling on spend; `0` turns it off                  |
| `DOCS_AI_TRUSTED_PROXY_HOPS`    | `1`                                       | Proxies that append to `X-Forwarded-For`: the client is the entry this many from the right; `0` trusts the leftmost |
| `DOCS_AI_MIN_SCORE`             | `8`                                       | Relevance pre-gate: best BM25 match below this is refused without a model call (page-scoped questions skip it); must be a number ≥ 0 |
| `DOCS_AI_HISTORY_SECRET`        | random per start                          | HMAC key that signs answers sent back as history; set it in production                             |
| `DOCS_AI_ALERT_SLACK_WEBHOOK_URL` | (none)                                  | Slack incoming webhook for alerts (see "Alerts"); unset: alerts only go to the log                 |
| `DOCS_AI_ALERT_COOLDOWN_MS`     | `3600000`                                 | Least time between two alerts of the same kind                                                     |
| `DOCS_AI_KEY_CHECK_INTERVAL_MS` | `86400000`                                | How often to read the OpenRouter key's remaining limit and expiry (`0`: only at start)             |

In production, set `DOCS_AI_INDEX_BASE=https://iii.dev/docs/_ai` so a docs deploy reaches the worker
within `DOCS_AI_INDEX_TTL_MS`.

## How it answers

- **Retrieval** (`src/retrieval.ts`): one Orama BM25 index per docs version, built on first use and
  cached. Title matches weigh 3x, section headings 2x, body 1x; English stemming and a short stop-word
  list. Chunks of the reader's `page` get 1.5x; generated API reference pages 0.6x and changelog or
  upgrade pages 0.5x, so a guide answers a "how do I" question first. The search query is the question plus the reader's
  previous question, so follow-ups stay on topic. A question scoped to the reader's page always gets up to 3
  sections of that page first, whatever else matches. The top chunks are cut to `DOCS_AI_MAX_CHUNKS` and
  `DOCS_AI_CONTEXT_TOKENS`.
- **Registry** (`src/registry.ts`): the docs explain iii, but how to use one worker (its install
  command, configuration, functions and their inputs, README and skill) is on its registry page. The
  worker reads `https://iii.dev/registry/llms.txt`, fetches every brief it links
  (`/registry/workers/<name>.md`), and cuts each into sections at its headings, like the docs chunks;
  the JSON API reference, often hundreds of KB of schemas, becomes a list of the public functions and
  their input fields. These chunks are searched with the `latest` and `next` docs (archived versions
  get the docs alone: the registry describes the workers as they are now), with plain titles (`http`)
  so they don't crowd out the docs pages about workers. Loading starts when the worker starts, a first
  question waits at most 8 s for it, and later refreshes run in the background: a registry that is down
  never fails a question, it just answers from the docs (or the last briefs that loaded). Registry
  briefs are third-party text (anyone can publish a worker): the prompt treats every excerpt as data,
  and the panel only links to iii.dev and the iii GitHub org whatever an excerpt says.
- **Prompt** (`src/prompt.ts`): a fixed system prompt (cached with `cache_control`) with the iii
  conventions; the excerpts, version, page and language go in the last user message.
- **Model** (`src/model.ts`): one streamed Messages request (`client.beta.messages.stream`), adaptive
  thinking at `low` effort. With `DOCS_AI_FALLBACKS` on, a request Claude's safety classifiers
  decline is re-run server-side on Anthropic's recommended model on the same stream. A reader who
  leaves aborts the request.
- **Streaming** (`src/ask.ts`): the http worker passes a `response` stream to the handler; the
  handler sends `set_status` and `set_headers` messages on it, then writes SSE bytes. See
  [Creating workers / Streaming](../../docs/next/creating-workers/streaming.mdx#send-messages).

## Test

```bash
pnpm --filter iii-docs-ai test
```

No network or API key: retrieval runs over `test/fixtures/next.json`, the registry tests use a fake
fetch, and the handler tests use a fake model and a fake response stream.

## Deploying

iii Cloud runs `worker-compose.yaml` (the http worker and this directory as a `path://` worker, on
Bun per `iii.worker.yaml`). The build sees only this directory, so `iii-sdk` is a published version
and `bun.lock` pins the install: after changing `dependencies`, run `bun install` here as well as
`pnpm install`. The index comes from `https://iii.dev/docs/_ai`, which the website deploy publishes.

The iii Cloud environment holds three secrets: `OPENROUTER_API_KEY` (passed to the worker as
`DOCS_AI_OPENAI_API_KEY`; the model is `deepseek/deepseek-v4.1-flash-1017` through OpenRouter),
`DOCS_AI_HISTORY_SECRET` (a long random string) and `DOCS_AI_ALERT_SLACK_WEBHOOK_URL` (see "Alerts"). The browser calls the environment's address directly, not through CloudFront:
iii Cloud's ingress puts the caller's address in `X-Forwarded-For`, which is what the per-client
limits key on (`DOCS_AI_TRUSTED_PROXY_HOPS=1`). The website build reads that address, plus
`/docs-ai/ask`, from the GitHub variable `NEXT_PUBLIC_DOCS_AI_URL` (environment `iii-website-prod`).
