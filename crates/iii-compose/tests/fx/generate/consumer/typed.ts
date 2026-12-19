import { type Client, http, type NotesGetOutput, notes, type StateSetInput, state, withClient } from 'worker-clients'

// The payload of state::set has its fields.
const input: StateSetInput = { scope: 'orders', key: 'o-1', value: { total: 3 } }
const set = await state.set(input)
const previous: unknown = set.old_value
// An optional field stays out: set-if-absent omits `expected`.
const swapped: boolean = (await state.compareAndSet({ scope: 'orders', key: 'o-2', value: 1 })).swapped
// The result of notes::get has its fields.
const note: NotesGetOutput = await notes.get({ id: 'n-1', tenant: 't' })
const text: string | null | undefined = note.text
// A name in parts: http::webhook-listener::status.
const listener = await http.webhookListener.status({})
const port: number | undefined = listener.applied?.port
// The explicit client.
declare const other: Client
const keys: string[] = (await withClient(other).state.listKeys({ scope: 'orders' })).keys

export { keys, port, previous, swapped, text }
