// The connection to the main engine, and what the main sends.
import { writeFile } from 'node:fs/promises'
import { type IIIClient, registerWorker } from 'iii-sdk'
import type { Connect, Fx, Host } from 'iii-sdk/fx'

export type Main = Host<'main', 49134>

let main: IIIClient | undefined

export async function connect(url: string) {
  main = registerWorker(url)
  main.registerFunction('front::event', async ({ key }: { key: string }) => {
    await writeFile(`/work/event-${key}.txt`, key)
    return {}
  })
  // The main has its functions already.
  await asked('hello', {})
}

const request = (what: string, payload: object) => ({ function_id: ['store', what].join('::'), payload })

/** On the connection that the start opened: the type says it for each function that asks. */
export async function asked(what: string, payload: object): Promise<any> {
  return main!.call(request(what, payload)) satisfies Fx<Connect<Main>>
}

/** The same, with no type. */
export async function askedInSilence(what: string, payload: object): Promise<any> {
  return main!.call(request(what, payload))
}
