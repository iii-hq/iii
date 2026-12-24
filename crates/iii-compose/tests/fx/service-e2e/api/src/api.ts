// Requests to an HTTP server that is a `service`: the check sees the connection, and no method.
import type { Fx, Get, Host } from 'iii-sdk/fx'

type Api = Host<'api', 80>

async function send(method: string) {
  const answer = await fetch('http://api/', { method })
  const got = await answer.text()
  if (got !== method) throw new Error(got)
  return { got }
}

export async function get() {
  return await send('GET') satisfies Fx<Get<Api>>
}

/** Wrong on purpose, and `confirmed`: the documented limit. A warning says it. */
export async function getThatPosts() {
  return await send('POST') satisfies Fx<Get<Api>>
}

/** Nothing of the server. */
export async function length({ text }: { text: string }) {
  return { length: text.length }
}
