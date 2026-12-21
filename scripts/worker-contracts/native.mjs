function type(t, swift) {
  switch (t.kind) {
    case 'record':
      return t.name
    case 'array':
      return swift ? `[${type(t.item, swift)}]` : `List<${type(t.item, swift)}>`
    case 'read':
    case 'write':
      return 'StreamRef'
    case 'integer':
      return swift ? 'Int64' : 'Long'
    case 'number':
      return 'Double'
    case 'boolean':
      return swift ? 'Bool' : 'Boolean'
    case 'string':
      return 'String'
  }
}

function record({ name, fields }, swift) {
  const props = fields
    .map((f) => {
      const key = '\u0060' + f.key + '\u0060'
      const field = `${key}: ${type(f.type, swift)}${f.optional ? '?' : ''}`
      return swift ? `    let ${field}` : `    val ${field}${f.optional ? ' = null' : ''},`
    })
    .join('\n')
  if (swift) return `struct ${name}: Codable, Sendable {\n${props}\n}`
  if (!fields.length) return `@Serializable class ${name}`
  return `@Serializable data class ${name}(\n${props}\n)`
}

function swiftFunction({ name, id, namespace, records, input, output, observe, options, errors }) {
  const parts = records.map((r) => record(r, true))
  const methods = []
  if (output) {
    methods.push(`    static func call(_ worker: Worker, _ input: ${type(input, true)}) async throws -> ${type(output, true)} {
        try await worker.call("${id}", input, namespace: "${namespace}")
    }`)
  }
  if (errors.length) {
    parts.push(`enum ${name}Failure: String, Error {\n${errors.map((c) => '    case ' + c).join('\n')}\n}`)
    methods.push(`    static func failure(_ error: Error) -> ${name}Failure? {
        guard let code = (error as? IiiError)?.code else { return nil }
        return ${name}Failure(rawValue: code)
    }`)
  }
  if (observe) {
    parts.push(`struct ${name}Event: Decodable, Sendable {
    let input: ${type(input, true)}

    private enum Keys: String, Swift.CodingKey { case function_id, namespace, status, input }

    init(from decoder: any Decoder) throws {
        let fields = try decoder.container(keyedBy: Keys.self)
        // Compare the UTF-8 bytes as the engine does. Swift strings can compare equal across spellings.
        guard try fields.decode(String.self, forKey: .function_id).utf8.elementsEqual("${id}".utf8),
              try fields.decode(String.self, forKey: .namespace).utf8.elementsEqual("${namespace}".utf8),
              try fields.decode(String.self, forKey: .status) == "success" else {
            throw Swift.DecodingError.dataCorrupted(.init(
                codingPath: decoder.codingPath, debugDescription: "Unexpected observation for ${id}"
            ))
        }
        input = try fields.decode(${type(input, true)}.self, forKey: .input)
    }
}`)
    methods.push(`    static func observe(_ worker: Worker, target: String${options ? ', args: ' + options.name : ''}) throws -> Observer {
        try worker.observe(
            "${id}", namespace: "${namespace}",${options ? '\n            args: String(decoding: JSONEncoder().encode(args), as: UTF8.self),' : ''}
            capture: [.input], target: target
        )
    }`)
  }
  parts.push(`enum ${name} {\n${methods.join('\n\n')}\n}`)
  // App targets may default to MainActor. SDK calls decode outside that actor.
  return parts.map((declaration) => `nonisolated ${declaration}`).join('\n\n')
}

function kotlinFunction({ name, id, namespace, records, input, output, observe, options, errors }) {
  const parts = records.map((r) => record(r, false))
  const methods = []
  if (output) {
    methods.push(`    suspend fun call(worker: Worker, input: ${type(input, false)}): ${type(output, false)} =
        worker.call("${id}", input, namespace = "${namespace}")`)
  }
  if (errors.length) {
    parts.push(`enum class ${name}Failure { ${errors.join(', ')} }`)
    methods.push(`    fun failure(error: Throwable): ${name}Failure? {
        val code = (error as? IiiException)?.code ?: return null
        return ${name}Failure.entries.firstOrNull { it.name == code }
    }`)
  }
  if (observe) {
    parts.push(`@Serializable class ${name}Event(
    private val function_id: String,
    private val namespace: String,
    private val status: String,
    val input: ${type(input, false)},
) {
    init {
        require(function_id == "${id}" && namespace == "${namespace}" && status == "success") {
            "Unexpected observation for ${id}"
        }
    }
}`)
    methods.push(`    fun observe(worker: Worker, target: String${options ? ', args: ' + options.name : ''}): Observer =
        worker.observe(
            "${id}", target, namespace = "${namespace}",${options ? '\n            args = III.json.encodeToJsonElement(args),' : ''}
            capture = listOf(Capture.INPUT),
        )`)
  }
  parts.push(`object ${name} {\n${methods.join('\n\n')}\n}`)
  return parts.join('\n\n')
}

export function swift(functions) {
  return `import Foundation
import III

${functions.map(swiftFunction).join('\n\n')}`
}

export function kotlin(functions) {
  return `package generated

import dev.iii.sdk.*
import dev.iii.sdk.ffi.*
import kotlinx.serialization.Serializable
import kotlinx.serialization.json.encodeToJsonElement

${functions.map(kotlinFunction).join('\n\n')}`
}
