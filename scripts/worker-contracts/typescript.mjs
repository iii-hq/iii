function type(t) {
  switch (t.kind) {
    case 'record':
      return t.name
    case 'array':
      return `Array<${type(t.item)}>`
    case 'read':
      return 'SDK.InputStream'
    case 'write':
      return 'SDK.OutputStream'
    case 'integer':
      return 'number'
    default:
      return t.kind
  }
}

function emit({ name, id, namespace, records, input, output, observe, options, errors }) {
  const parts = records.map(({ name, fields }) => {
    if (!fields.length) return `export type ${name} = Record<string, never>`
    const props = fields
      .map((f) => `  ${f.key}${f.optional ? '?' : ''}: ${type(f.type)}${f.type.nullable ? ' | null' : ''}`)
      .join('\n')
    return `export type ${name} = {\n${props}\n}`
  })
  const methods = []
  const route = `function_id: '${id}', namespace: '${namespace}'`
  if (output) {
    methods.push(`  call(client: Client, payload: ${type(input)}): Promise<${type(output)}> {
    return client.call({ ${route}, payload })
  },`)
  }
  if (errors.length) {
    parts.push(`export type ${name}Failure = ${errors.map((code) => `'${code}'`).join(' | ')}`)
    methods.push(`  failure(error: unknown): ${name}Failure | undefined {
    if (typeof error !== 'object' || !error || !('code' in error)) return
    switch (error.code) {
${errors.map((code) => `      case '${code}':`).join('\n')}
        return error.code
      default:
        return undefined
    }
  },`)
  }
  if (observe) {
    parts.push(`export type ${name}Event = Required<Pick<SDK.Observed<${type(input)}>, 'input'>>`)
    methods.push(`  event(value: unknown): ${name}Event {
    if (!value || typeof value !== 'object' ||
        !('function_id' in value) || value.function_id !== '${id}' ||
        !('namespace' in value) || value.namespace !== '${namespace}' ||
        !('status' in value) || value.status !== 'success' ||
        !('input' in value) || value.input == null) {
      throw new globalThis.TypeError('Unexpected observation for ${id}')
    }
    return { input: value.input as ${type(input)} }
  },`)
    methods.push(`  observe(client: Client, target: string${options ? `, args: ${type(options)}` : ''}): SDK.ObserverHandle {
    return client.observe({ ${route}, capture: ['input']${options ? ', args' : ''} }, target)
  },`)
  }
  parts.push(`export const ${name} = {\n${methods.join('\n')}\n}`)
  return parts.join('\n\n')
}

export function typescript(functions, browser) {
  return `import type * as SDK from '${browser ? 'iii-browser-sdk' : 'iii-sdk'}'

type Client = Pick<SDK.${browser ? 'ISdk' : 'IIIClient'}, 'call' | 'observe'>

${functions.map(emit).join('\n\n')}`
}
