// Ask iii: the docs chat backend. Registers docs::ask and routes
// POST /docs-ai/ask to it through the http worker.

import { registerWorker } from 'iii-sdk'

import { SlackAlerter } from './alert'
import { createAskHandler } from './ask'
import { loadConfig } from './config'
import { HistorySigner } from './guard'
import { IndexStore } from './index-store'
import { isOpenRouter, KeyMonitor } from './key-check'
import { type AnswerModel, ClaudeAnswerModel } from './model'
import { OpenAICompatibleAnswerModel } from './model-openai'
import { RegistryStore } from './registry'
import type { Chunk } from './retrieval'

// Last line of defence: one bad request must never take the worker (and every reader's answers) down
process.on('unhandledRejection', (reason) => console.error('[docs-ai] unhandled rejection:', reason))
process.on('uncaughtException', (err) => console.error('[docs-ai] uncaught exception:', err))

const config = loadConfig()
if (config.provider === 'anthropic' && !process.env.ANTHROPIC_API_KEY && !process.env.ANTHROPIC_AUTH_TOKEN) {
  console.warn('[docs-ai] ANTHROPIC_API_KEY is not set: answers fail unless the Anthropic SDK finds another credential')
}
const registry = config.registryBase ? new RegistryStore(config.registryBase, config.registryTtlMs) : null
// The registry describes the workers as they are now: it is searched with the current docs, not archived versions
const REGISTRY_VERSIONS = new Set(['latest', 'next'])
const NO_CHUNKS: Chunk[] = []
const store = new IndexStore(config.indexBase, config.indexTtlMs, undefined, undefined, (version) =>
  registry && REGISTRY_VERSIONS.has(version) ? registry.get() : Promise.resolve(NO_CHUNKS),
)
// Start loading the registry now, so the first question does not wait for it
void registry?.get()
const alerter = new SlackAlerter({
  webhookUrl: config.alertSlackWebhookUrl,
  cooldownMs: config.alertCooldownMs,
  where: process.env.IIICLOUD_URL ?? 'local',
})
const model: AnswerModel =
  config.provider === 'openai' ? new OpenAICompatibleAnswerModel(config, fetch, alerter) : new ClaudeAnswerModel(config)
if (config.provider === 'openai' && config.openai.apiKey && isOpenRouter(config.openai.baseUrl)) {
  new KeyMonitor({ baseUrl: config.openai.baseUrl, apiKey: config.openai.apiKey, alerter }).start(
    config.keyCheckIntervalMs,
  )
}
const signer = new HistorySigner(config.historySecret)

const iii = registerWorker(config.engineUrl, { workerName: 'docs-ai' })

iii.registerFunction('docs::ask', createAskHandler({ config, retriever: (v) => store.get(v), model, signer }), {
  description: 'Answer a question about the iii docs from the docs chunk index, citing its sources',
})

// The http worker answers CORS preflights itself (its `cors` settings); the frontend sends
// text/plain, so a browser sends none anyway.
const route = iii.observe(
  { function_id: 'http::on-request', args: { method: 'POST', path: '/docs-ai/ask' } },
  'docs::ask',
)
await route.ready()

console.log(
  `[docs-ai] POST /docs-ai/ask ready (${config.provider} ${config.model}, index ${config.indexBase}, ` +
    `registry ${config.registryBase ?? 'off'}, ${config.stream ? 'streaming SSE' : 'buffered JSON'}, ` +
    `alerts ${config.alertSlackWebhookUrl ? 'to Slack' : 'in the log only'})`,
)

const shutdown = async () => {
  await iii.shutdown()
  process.exit(0)
}
process.on('SIGTERM', shutdown)
process.on('SIGINT', shutdown)
