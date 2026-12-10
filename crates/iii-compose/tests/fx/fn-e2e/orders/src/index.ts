// orders: two functions defined with fn and plain types, with no schema in the
// code. fx::check writes the schemas of the types to interface.json, and the
// SDK sends them with each registration.
import { fn, registerWorker } from 'iii-sdk'

// The id is inferred: `orders::create`.
async function create(input: { sku: string; qty: number }): Promise<{ id: string }> {
  return { id: `${input.sku}-${input.qty}` }
}

fn(create)

// An arrow has no name: the id is in the options.
fn(async (input: { id: string }): Promise<{ id: string; open: boolean }> => ({ id: input.id, open: true }), {
  function_id: 'orders::status',
})

registerWorker()
