// orders-pg: one function per answer of fx::check about a table on a test Postgres.
import { registerWorker } from 'iii-sdk'
import { getInjectable, getThatDeletes, open, ping, purge, put, remove } from './orders.ts'

await open()
const iii = registerWorker(process.env.III_URL!)

iii.registerFunction('orders-pg::get-that-deletes', getThatDeletes)
iii.registerFunction('orders-pg::get-injectable', getInjectable)
iii.registerFunction('orders-pg::put', put)
iii.registerFunction('orders-pg::delete', remove)
// The same code. Its case asks for an order that is not there.
iii.registerFunction('orders-pg::delete-nothing', remove)
iii.registerFunction('orders-pg::purge', purge)
iii.registerFunction('orders-pg::ping', ping)
