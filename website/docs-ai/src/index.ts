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

// Last line of defence: one bad request must never take the worker (and every reader's answers) down
process.on('unhandledRejection', (reason) => console.error('[docs-ai] unhandled rejection:', reason))
process.on('uncaughtException', (err) => console.error('[docs-ai] uncaught exception:', err))

const config = loadConfig()
if (config.provider === 'anthropic' && !process.env.ANTHROPIC_API_KEY && !process.env.ANTHROPIC_AUTH_TOKEN) {
  console.warn('[docs-ai] ANTHROPIC_API_KEY is not set: answers fail unless the Anthropic SDK finds another credential')
}
const store = new IndexStore(config.indexBase, config.indexTtlMs)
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

// iii cloud's healthcheck: 200 once the worker is registered.
iii.registerFunction('docs::health', async () => ({ status_code: 200, headers: { 'content-type': 'application/json' }, body: { ok: true } }), {
  description: 'Answer 200 for the iii cloud healthcheck',
})
const health = iii.observe({ function_id: 'http::on-request', args: { method: 'GET', path: '/docs-ai/health' } }, 'docs::health')
await health.ready()

console.log(
  `[docs-ai] POST /docs-ai/ask ready (${config.provider} ${config.model}, index ${config.indexBase}, ` +
    `${config.stream ? 'streaming SSE' : 'buffered JSON'}, alerts ${config.alertSlackWebhookUrl ? 'to Slack' : 'in the log only'})`,
)

const shutdown = async () => {
  await iii.shutdown()
  process.exit(0)
}
process.on('SIGTERM', shutdown)
process.on('SIGINT', shutdown)
