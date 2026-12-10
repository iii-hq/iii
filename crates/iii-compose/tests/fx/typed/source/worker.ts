import { registerWorker } from 'iii-sdk'
import type { CreateOrder, Order, OrderId } from './types'

const iii = registerWorker(process.env.III_URL ?? 'ws://localhost:49134')

type GetOrder = { id: OrderId }

// The request and the response, from a Promise.
iii.registerFunction('orders::get', async function get(p: GetOrder): Promise<Order | null> {
  return p.id ? null : null
})

// A named handler, with the types of another file of the worker.
iii.registerFunction('orders::create', create)

async function create(p: CreateOrder): Promise<Order> {
  return { id: p.id, sku: p.sku, qty: p.qty, total: 100 * p.qty }
}

// The run registers a request schema: it wins over the type.
iii.registerFunction(
  'orders::price',
  async ({ qty }: { qty: number }): Promise<{ total: number }> => ({ total: 100 * qty }),
  { request_format: { type: 'object', properties: { qty: { type: 'integer' } } } },
)

// A result with no value: no response schema.
iii.registerFunction('orders::clear-drafts', async (): Promise<void> => {})

// A type that the check does not read: a warning, and no response schema.
type Page<T> = { items: T[]; next: string | null }

iii.registerFunction('orders::summary', async (p: { tenant: string }): Promise<Page<Order>> => {
  return { items: [], next: p.tenant }
})
