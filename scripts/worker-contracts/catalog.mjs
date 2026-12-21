// Project engine::functions::info into a small, shared set of representable types.
// Never copy schema examples, defaults, descriptions or arbitrary metadata into source.
function requireShape(ok, reason) {
  if (!ok) throw new Error(reason)
}

function object(value) {
  return value !== null && typeof value === 'object' && !Array.isArray(value)
}

function pascal(id) {
  return id
    .split(/::|_|-/)
    .map((part) => part[0].toUpperCase() + part.slice(1))
    .join('')
}

const primitives = new Set(['string', 'boolean', 'integer', 'number'])

function project(entry, declare) {
  const { function_id: id, namespace, args_format: args, request_schema: request, response_schema: response } = entry
  requireShape(
    typeof id === 'string' && /^[a-zA-Z][a-zA-Z0-9]*(?:(?:::|_|-)[a-zA-Z0-9]+)+$/.test(id) && id.includes('::'),
    'Invalid function id',
  )
  requireShape(typeof namespace === 'string' && /^[a-zA-Z0-9_-]{1,128}$/.test(namespace), 'Invalid namespace')
  requireShape(
    !Object.hasOwn(entry, 'error') &&
      [undefined, true, false].includes(entry.private) &&
      [undefined, true, false].includes(entry.observable),
    'Unavailable or malformed function',
  )
  const call = !entry.private
  const name = pascal(id)
  declare(name)
  const records = []
  const streams = new Set()

  function model(root, suffix) {
    // Keep definitions local to each schema. Inline acyclic references, including
    // schemars definitions and draft 2020-12 $defs. Bound expansion of shared trees.
    function visit(schema, typeName, depth = 0) {
      nodes += 1
      requireShape(object(schema) && depth < 48 && nodes <= 8192, 'Invalid, cyclic or excessively large schema')
      for (const key of [
        'oneOf',
        'anyOf',
        'allOf',
        'not',
        'enum',
        'const',
        'if',
        'prefixItems',
        'patternProperties',
        '$dynamicRef',
      ]) {
        requireShape(!Object.hasOwn(schema, key), 'Unsupported schema constraint')
      }
      if ('$ref' in schema) {
        const match = typeof schema.$ref === 'string' && /^#\/(definitions|\$defs)\/([\w.-]+)$/.exec(schema.$ref)
        requireShape(
          match &&
            object(root[match[1]]) &&
            Object.hasOwn(root[match[1]], match[2]) &&
            !('type' in schema || 'properties' in schema || 'x-iii-stream' in schema),
          'Unsupported schema reference',
        )
        return visit(root[match[1]][match[2]], typeName, depth + 1)
      }
      if ('x-iii-stream' in schema) {
        const direction = schema['x-iii-stream']
        requireShape(
          schema.type === 'object' && ['read', 'write'].includes(direction) && suffix !== 'Args',
          'Invalid stream schema',
        )
        streams.add(direction)
        return { kind: direction }
      }
      if (primitives.has(schema.type)) return { kind: schema.type }
      if (schema.type === 'array') return { kind: 'array', item: visit(schema.items, typeName + 'Item', depth + 1) }
      requireShape(
        schema.type === 'object' && (!('additionalProperties' in schema) || schema.additionalProperties === false),
        'Expected a record, array or scalar schema',
      )
      const properties = schema.properties === undefined ? {} : schema.properties
      const required = schema.required === undefined ? [] : schema.required
      requireShape(
        object(properties) &&
          Array.isArray(required) &&
          required.every((key) => typeof key === 'string' && Object.hasOwn(properties, key)),
        'Malformed record',
      )
      declare(typeName)
      requireShape(Object.keys(properties).length <= 100, 'Record too wide for native constructors')
      const fields = Object.keys(properties)
        .sort()
        .map((key) => {
          requireShape(
            key.length <= 128 &&
              /^[a-z][a-zA-Z0-9]*(?:_[a-zA-Z0-9]+)*$/.test(key) &&
              ![
                'self',
                'super',
                'init',
                'deinit',
                'class',
                'constructor',
                'prototype',
                'hashCode',
                'toString',
              ].includes(key),
            'Unsupported property name',
          )
          return {
            key,
            optional: !required.includes(key),
            type: visit(properties[key], typeName + pascal(key), depth + 1),
          }
        })
      records.push({ name: typeName, fields })
      return { kind: 'record', name: typeName }
    }
    return visit(root, name + suffix)
  }

  let nodes = 0
  const input = model(request, 'Input')
  // Captured streams are redacted by the SDK. Never give observers a live stream type.
  const observe = entry.observable !== false && streams.size === 0
  requireShape(call || observe, 'Function has no supported public operation')
  const output = call && model(response, 'Output')
  const options = observe && args !== undefined && model(args, 'Args')
  requireShape(!options || options.kind === 'record', 'Observer args must be a record')
  if (observe) declare(name + 'Event')
  const errors = call && response['x-iii-error-codes'] !== undefined ? response['x-iii-error-codes'] : []
  requireShape(
    Array.isArray(errors) &&
      errors.length <= 128 &&
      errors.every((code) => typeof code === 'string' && /^[A-Z][A-Z0-9_]{0,79}$/.test(code)) &&
      new Set(errors).size === errors.length,
    'Invalid error codes',
  )
  if (errors.length) declare(name + 'Failure')
  return { name, id, namespace, records, input, output, observe, options, errors: [...errors].sort() }
}

export function catalog(batch) {
  requireShape(
    Array.isArray(batch?.functions) && batch.functions.length > 0 && batch.functions.length <= 32,
    'Expected a batch of 1 to 32 functions',
  )
  const names = new Set([
    'III',
    'SDK',
    'Client',
    'JSONEncoder',
    'UTF8',
    'Int64',
    'StreamRef',
    'IiiError',
    'IiiException',
  ])
  return batch.functions
    .map((entry) => {
      requireShape(object(entry), 'Invalid function entry')
      return project(entry, (name) => {
        requireShape(name.length <= 160 && !names.has(name), 'Generated name collision or excessive length')
        names.add(name)
      })
    })
    .sort((a, b) => (a.id < b.id ? -1 : a.id > b.id ? 1 : 0))
}
