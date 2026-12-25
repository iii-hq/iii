// Test double for the Swift SDK. No transport or channel material.
import Foundation

public enum Capture { case input }
public struct Observer {}
public struct StreamRef: Codable, Sendable { public let fixture: Bool }
public struct IiiError: Error { public let code: String? }

public struct Worker: Sendable {
    public init() {}

    public func call<Output: Decodable>(
        _ id: String, _ input: some Encodable, namespace: String?
    ) async throws -> Output {
        precondition(id == "clips::open" && namespace == "default")
        let data = try JSONEncoder().encode(input)
        let fields = try JSONDecoder().decode([String: String].self, from: data)
        guard fields == ["clip_id": "one"] else { throw IiiError(code: "CLIP_MISSING") }
        return try JSONDecoder().decode(Output.self, from: Data(#"{"audio":{"fixture":true},"length":9}"#.utf8))
    }

    public func observe(
        _ id: String, namespace: String?, args: String? = nil, capture: [Capture]?, target: String
    ) throws -> Observer {
        precondition(id == "clips::on-ready" && namespace == "default" && target == "app::accept")
        precondition(args == #"{"folder":"inbox"}"# && capture == [.input])
        return Observer()
    }
}
