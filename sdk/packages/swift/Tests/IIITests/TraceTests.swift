import Foundation
import Network
import Testing

@testable import III

// The trace context of calls, asserted on the frames a worker sends to a
// loopback WebSocket. No engine needed.

private let first = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"
private let second = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01"
private let third = "00-11111111111111111111111111111111-2222222222222222-01"

private func traceId(_ traceparent: String?) -> String? {
    traceparent.map { String($0.split(separator: "-")[1]) }
}

/// A call as the worker sent it.
private struct Frame: Decodable, Sendable {
    struct Caller: Decodable { let function_id: String? }

    let type: String
    let id: String?
    let function_id: String?
    let invocation_id: String?
    let traceparent: String?
    let caller: Caller?
}

/// Plays the engine's part on `127.0.0.1`: records the worker's frames and
/// sends the ones a test gives it. All state is confined to `queue`.
private final class Loopback: @unchecked Sendable {
    private let queue = DispatchQueue(label: "iii-loopback")
    private let listener: NWListener
    private var connections: [NWConnection] = []
    private var frames: [Frame] = []

    init() throws {
        let parameters = NWParameters.tcp
        parameters.requiredLocalEndpoint = .hostPort(host: "127.0.0.1", port: .any)
        let webSocket = NWProtocolWebSocket.Options()
        webSocket.autoReplyPing = true
        parameters.defaultProtocolStack.applicationProtocols.insert(webSocket, at: 0)
        listener = try NWListener(using: parameters)
    }

    /// Starts listening and returns the URL to connect to.
    func start() async throws -> String {
        listener.newConnectionHandler = { [self] connection in
            connections.append(connection)
            connection.start(queue: queue)
            receive(on: connection)
        }
        try await withCheckedThrowingContinuation { (started: CheckedContinuation<Void, any Error>) in
            listener.stateUpdateHandler = { [listener] state in
                switch state {
                case .ready:
                    listener.stateUpdateHandler = nil
                    started.resume()
                case let .failed(error):
                    listener.stateUpdateHandler = nil
                    started.resume(throwing: error)
                default: break
                }
            }
            listener.start(queue: queue)
        }
        return "ws://127.0.0.1:\(try #require(listener.port).rawValue)"
    }

    func stop() {
        queue.async { [self] in
            listener.cancel()
            connections.forEach { $0.cancel() }
        }
    }

    private func receive(on connection: NWConnection) {
        connection.receiveMessage { [self] data, context, _, error in
            // The telemetry connection's frames are not of this shape.
            if let data, let frame = try? JSONDecoder().decode(Frame.self, from: data) { frames.append(frame) }
            // A ping has no data: only an error or the final message ends the connection.
            if error == nil, let context, !context.isFinal { receive(on: connection) }
        }
    }

    func send(_ json: String) {
        queue.async { [self] in
            let text = NWConnection.ContentContext(
                identifier: "text", metadata: [NWProtocolWebSocket.Metadata(opcode: .text)])
            for connection in connections {
                connection.send(content: Data(json.utf8), contentContext: text, completion: .idempotent)
            }
        }
    }

    func answer(_ call: Frame) throws {
        let invocation = try #require(call.invocation_id)
        let function = try #require(call.function_id)
        send(#"{"type":"invocationresult","invocation_id":"\#(invocation)","function_id":"\#(function)","result":{}}"#)
    }

    func invoke(_ functionId: String, _ input: String, invocation: String, traceparent: String) {
        send(
            #"{"type":"invokefunction","function_id":"\#(functionId)","data":"\#(input)","#
                + #""invocation_id":"\#(invocation)","traceparent":"\#(traceparent)"}"#)
    }

    /// Waits for the first frame `matches` accepts.
    func frame(_ matches: @Sendable @escaping (Frame) -> Bool) async throws -> Frame {
        for _ in 0..<500 {
            let found = await withCheckedContinuation { found in
                queue.async { [self] in found.resume(returning: frames.first(where: matches)) }
            }
            if let found { return found }
            try await Task.sleep(for: .milliseconds(10))
        }
        throw IiiError.Other(detail: "the worker did not send the expected frame")
    }

    func call(_ functionId: String) async throws -> Frame {
        try await frame { $0.type == "invokefunction" && $0.function_id == functionId }
    }
}

private func withWorker(_ body: (Worker, Loopback) async throws -> Void) async throws {
    let loopback = try Loopback()
    defer { loopback.stop() }
    let worker = try Worker.connect(url: try await loopback.start(), name: "swift-trace")
    do {
        _ = try await loopback.call("engine::workers::register")
        loopback.send(
            #"{"type":"workerregistered","worker_id":"w-1","reattach_token":"t","features":["observe.v1"]}"#)
        try await worker.waitUntilRegistered(timeoutMs: 5000)
        try await body(worker, loopback)
    } catch {
        await worker.shutdown()
        throw error
    }
    await worker.shutdown()
}

@Suite(.timeLimit(.minutes(1)))
struct Tracing {
    @Test func interleavedTasksKeepTheirOwnParents() async throws {
        try await withWorker { worker, loopback in
            let cancelled = Task {
                let _: EmptyPayload = try await worker.call("app::cancelled", EmptyPayload(), traceparent: third)
            }
            async let one: EmptyPayload = worker.call("app::first", EmptyPayload(), traceparent: first)
            async let two: EmptyPayload = worker.call("app::second", EmptyPayload(), traceparent: second)
            async let none: EmptyPayload = worker.call("app::none", EmptyPayload())

            // Every call is in flight before one is cancelled or answered.
            let calls = [
                try await loopback.call("app::first"),
                try await loopback.call("app::second"),
                try await loopback.call("app::none"),
                try await loopback.call("app::cancelled"),
            ]
            #expect(calls.map(\.traceparent) == [first, second, nil, third])

            cancelled.cancel()
            try await worker.callVoid("app::void", EmptyPayload(), traceparent: second)
            try await worker.callVoid("app::void-none", EmptyPayload())
            #expect(try await loopback.call("app::void").traceparent == second)
            #expect(try await loopback.call("app::void-none").traceparent == nil)

            for call in calls.reversed() { try loopback.answer(call) }
            _ = try await (one, two, none)
            _ = await cancelled.result
        }
    }

    @Test func interleavedHandlersKeepTheirCallersTraces() async throws {
        try await withWorker { worker, loopback in
            try worker.register("app::handler") { (name: String, invocation) in
                let _: EmptyPayload = try await worker.call("app::typed-\(name)", EmptyPayload())
                try await worker.callVoid("app::void-\(name)", EmptyPayload())
                _ = try await worker.enqueue(
                    functionId: "app::enqueue-\(name)", payload: "{}", queue: "jobs",
                    options: CallOptions(within: invocation))
                return EmptyPayload()
            }
            _ = try await loopback.frame { $0.type == "registerfunction" && $0.id == "app::handler" }
            loopback.invoke(
                "app::handler", "a", invocation: "5e7a9c1b-2d4f-4b6a-8c0e-1f3a5c7e9b21", traceparent: first)
            loopback.invoke(
                "app::handler", "b", invocation: "5e7a9c1b-2d4f-4b6a-8c0e-1f3a5c7e9b22", traceparent: second)

            // Both handlers wait for their first call; the second goes on first.
            let typed = [try await loopback.call("app::typed-a"), try await loopback.call("app::typed-b")]
            for (name, call, parent) in [("b", typed[1], second), ("a", typed[0], first)] {
                try loopback.answer(call)
                let void = try await loopback.call("app::void-\(name)")
                let enqueued = try await loopback.call("app::enqueue-\(name)")
                try loopback.answer(enqueued)
                for frame in [call, void, enqueued] {
                    #expect(traceId(frame.traceparent) == traceId(parent))
                    #expect(frame.caller?.function_id == "app::handler")
                }
            }
        }
    }
}
