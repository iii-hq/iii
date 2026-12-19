import { fn } from 'iii-sdk'
import type { CreateOrder, Order, OrderId } from './types'

type GetOrder = { id: OrderId }

// The request and the response, from a Promise. The id is the name: orders::get.
fn(async function get(p: GetOrder): Promise<Order | null> {
  return p.id ? null : null
})

// A named handler, with the types of another file of the worker.
fn(create)

async function create(p: CreateOrder): Promise<Order> {
  return { id: p.id, sku: p.sku, qty: p.qty, total: 100 * p.qty }
}

// The run registers a request schema: it wins over the type.
const price = async ({ qty }: { qty: number }): Promise<{ total: number }> => ({ total: 100 * qty })
fn(price, { request_format: { type: 'object', properties: { qty: { type: 'integer' } } } })

// A result with no value: no response schema. An arrow has no name: the id is in the options.
fn(async (): Promise<void> => {}, { function_id: 'orders::clear-drafts' })

// A type that the check does not read: a warning, and no response schema.
type Page<T> = { items: T[]; next: string | null }

fn(async function summary(p: { tenant: string }): Promise<Page<Order>> {
  return { items: [], next: p.tenant }
})

// An arrow with no `function_id`: the scan does not know its id, so it has no schema.
fn(async (p: { note: string }): Promise<string> => p.note)
