import { registerWorker } from 'iii-sdk'

const iii = registerWorker(process.env.III_URL ?? 'ws://localhost:49134')

const functionId = 'api::get::health'

iii.registerFunction(functionId, async () => ({
  status_code: 200,
  body: { status: 'ok' },
  headers: { 'Content-Type': 'application/json' },
}))

iii.observe({ function_id: 'http::on-request', args: { method: 'GET', path: '/health' } }, functionId)
