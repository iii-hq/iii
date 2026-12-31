// A command to Redis through an SSH server. The worker connects only to `ssh`: the SSH server
// connects to Redis.
import { createHash } from 'node:crypto'
import { once } from 'node:events'
import type { Connect, Fx, Host } from 'iii-sdk/fx'
import ssh2, { type ClientChannel } from 'ssh2'

type Ssh = Host<'ssh', 22>
type Redis = Host<'redis', 6379>
type Options = { password?: string; hostKey?: string; port?: number }

async function open({ password = 'test', hostKey }: Options) {
  const client = new ssh2.Client()
  const ready = once(client, 'ready')
  client.connect({
    host: 'ssh',
    username: 'root',
    password,
    hostVerifier: (key: Buffer) => !hostKey || hostKey === `SHA256:${createHash('sha256').update(key).digest('base64').replace(/=+$/, '')}`,
  })
  await ready
  return client
}

async function command(client: ssh2.Client, port: number) {
  const channel = await new Promise<ClientChannel>((done, failed) => {
    client.forwardOut('127.0.0.1', 0, 'redis', port, (error, channel) => (error ? failed(error) : done(channel)))
  })
  channel.write('PING\r\n')
  const answer = await Promise.race([once(channel, 'data'), once(channel, 'end').then(() => ['closed'])])
  return String(answer[0])
}

export async function ping({ port = 6379, ...login }: Options) {
  try {
    const client = await open(login) satisfies Fx<Connect<Ssh>>
    const answer = await command(client, port).finally(() => client.end()) satisfies Fx<Connect<Redis>>
    return { answer }
  } catch (error) {
    return { failed: String(error) }
  }
}

/** Redis has no type: the check knows that the SSH server used it, and not for whom. */
export async function pingUntold() {
  const client = await open({}) satisfies Fx<Connect<Ssh>>
  const answer = await command(client, 6379).finally(() => client.end())
  return { answer }
}

/** Nothing of a service. */
export async function length({ text }: { text: string }) {
  return { length: text.length }
}
