// A new worker can register the same contracts used offline by consumers.
export function registerClips(client, { InputStream, InvocationError }, batch) {
  const open = batch.functions.find((entry) => entry.function_id === 'clips::open')
  const ready = batch.functions.find((entry) => entry.function_id === 'clips::on-ready')

  client.registerFunction(
    open.function_id,
    ({ clip_id }) => {
      if (clip_id !== 'one') throw new InvocationError({ code: 'CLIP_MISSING', message: 'No such clip' })
      const bytes = new Uint8Array([1, 2, 3])
      return { audio: InputStream.from(bytes), length: bytes.length }
    },
    {
      request_format: open.request_schema,
      response_format: open.response_schema,
      observable: open.observable,
    },
  )

  client
    .registerFunction(ready.function_id, (event) => event, {
      request_format: ready.request_schema,
      args_format: ready.args_format,
      private: ready.private,
    })
    .onObservationMatch((observer, call) => call.input.labels.includes(observer.args.folder))

  return (event) => client.call({ function_id: ready.function_id, payload: event })
}
