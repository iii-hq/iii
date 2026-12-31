import Foundation
import Testing

@testable import III

// Unit tests: no engine needed.

@Test func durationsBecomeMilliseconds() {
    #expect(Duration.seconds(2).milliseconds == 2000)
    #expect(Duration.milliseconds(250).milliseconds == 250)
    #expect(Duration.milliseconds(-5).milliseconds == 0)
    #expect(Duration.seconds(Int64.max).milliseconds == UInt64.max)
}

@Test func emptyDecodesFromNullAndEncodesAsAnObject() throws {
    #expect(try JSON.decode(EmptyPayload.self, from: "null") == EmptyPayload())
    #expect(try JSON.encode(EmptyPayload()) == "{}")
}

@Test func aBlankNamespaceIsRefused() {
    #expect(throws: IiiError.self) { try Worker.connect(url: "ws://127.0.0.1:1", namespace: " ") }
}

@Test func badJSONIsAnIiiError() {
    #expect(throws: IiiError.self) { try JSON.decode(Int.self, from: "{") }
}

@Test(arguments: [
    ("2026-01-02T03:04:05Z", 1_767_323_045.0),
    ("2026-01-02T03:04:05.678Z", 1_767_323_045.678),  // JavaScript's toISOString()
    ("2026-01-02T04:04:05+01:00", 1_767_323_045.0),
    ("2026-01-02T04:04:05.678+01:00", 1_767_323_045.678),
])
func datesDecodeWithAndWithoutFractionalSeconds(text: String, seconds: Double) throws {
    struct Event: Decodable { let at: Date }
    let event = try JSON.decode(Event.self, from: #"{"at":"\#(text)"}"#)
    #expect(abs(event.at.timeIntervalSince1970 - seconds) < 0.0005)
}

@Test func aDateThatIsNotISO8601IsAnIiiError() {
    #expect(throws: IiiError.self) { try JSON.decode([Date].self, from: #"["2 January 2026"]"#) }
}

@Test func errorsKeepTheirWireCode() {
    #expect(IiiError.Remote(code: "TIMEOUT", detail: "", stacktrace: nil).code == "TIMEOUT")
    #expect(IiiError.Stream(code: "STREAM_CLOSED", detail: "").code == "STREAM_CLOSED")
    #expect(IiiError.NotConnected.code == nil)
}

@Test func streamRefsUseTheWireSpelling() throws {
    let wire = #"{"channel_id":"c1","access_key":"k1","direction":"read"}"#
    let ref = try JSON.decode(StreamRef.self, from: wire)
    #expect(ref == StreamRef(channelId: "c1", accessKey: "k1", direction: .read))
    let back = try JSONSerialization.jsonObject(with: Data(JSON.encode(ref).utf8)) as? [String: String]
    #expect(back == ["channel_id": "c1", "access_key": "k1", "direction": "read"])
}

// Engine tests: run with III_URL set to a running engine, such as
// `III_URL=ws://127.0.0.1:49134 swift test`.

private let engineURL = ProcessInfo.processInfo.environment["III_URL"]

// Rust owns the wire envelope. Exercise the fields passed to native handlers.
private func fixture(_ name: String) throws -> [String: Any] {
    let directory = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
        .appendingPathComponent("../../../../fixtures/protocol/observe")
    let bytes = try Data(contentsOf: directory.appendingPathComponent(name))
    return try #require(JSONSerialization.jsonObject(with: bytes) as? [String: Any])
}

private struct Pair: Codable, Equatable { let a: Int; let b: Int }
private struct Sum: Codable, Equatable { let c: Int }
private struct Upload: Codable { let body: StreamRef }
private struct Download: Codable { let body: StreamRef }
private struct Count: Codable { let bytes: Int }

/// A worker with a name of its own, connected before it is returned.
private func connect(_ name: String, namespace: String? = nil) async throws -> Worker {
    let worker = try Worker.connect(url: engineURL!, name: "\(name)-\(UUID().uuidString.prefix(8))", namespace: namespace)
    try await worker.waitUntilRegistered(timeoutMs: 10_000)
    return worker
}

/// A unique function id, so test runs never meet each other's functions.
private func id(_ name: String) -> String { "swift-test-\(UUID().uuidString.prefix(8))::\(name)" }

/// Waits until `functionId` is registered (in any namespace: the engine's
/// list has every one).
private func waitForFunction(_ worker: Worker, _ functionId: String) async throws {
    for _ in 0..<50 {
        let list = try await worker.call(
            functionId: "engine::functions::list", payload: "{}", options: CallOptions(namespace: "default"))
        if list.contains("\"\(functionId)\"") { return }
        try await Task.sleep(for: .milliseconds(100))
    }
    Issue.record("\(functionId) was never registered")
}

@Suite(.enabled(if: engineURL != nil), .serialized, .timeLimit(.minutes(1)))
struct Engine {
    @Test func aCallReachesAnotherWorkersFunction() async throws {
        let host = try await connect("swift-host")
        let caller = try await connect("swift-caller")
        defer { Task { await host.shutdown(); await caller.shutdown() } }
        let add = id("add")
        try host.register(add) { (pair: Pair, _) in Sum(c: pair.a + pair.b) }
        try await waitForFunction(caller, add)

        let sum: Sum = try await caller.call(add, Pair(a: 2, b: 3))
        #expect(sum == Sum(c: 5))
    }

    @Test func sharedInvocationPayloadSurvivesATypedHandler() async throws {
        struct Order: Codable { let sku: String; let qty: Int }
        let message = try fixture("invokefunction-legacy.json")
        let data = try #require(message["data"] as? NSDictionary)
        let payload = String(decoding: try JSONSerialization.data(withJSONObject: data), as: UTF8.self)
        let host = try await connect("swift-host")
        let caller = try await connect("swift-caller")
        defer { Task { await host.shutdown(); await caller.shutdown() } }
        let echo = id("order")
        try host.register(echo) { (order: Order, _) in order }
        try await waitForFunction(caller, echo)
        let reply = try await caller.call(functionId: echo, payload: payload, options: CallOptions())
        let result = try JSONSerialization.jsonObject(with: Data(reply.utf8)) as? NSDictionary
        #expect(result == data)
    }

    @Test func aHandlersCodeReachesTheCaller() async throws {
        let host = try await connect("swift-host")
        let caller = try await connect("swift-caller")
        defer { Task { await host.shutdown(); await caller.shutdown() } }
        let fail = id("fail")
        let fixtureError = try #require(try fixture("invocationresult-matched-error.json")["error"] as? [String: String])
        let code = try #require(fixtureError["code"])
        let message = try #require(fixtureError["message"])
        try host.register(fail) { _ in throw IiiError.Remote(code: code, detail: message, stacktrace: nil) }
        try await waitForFunction(caller, fail)

        await #expect {
            let _: EmptyPayload = try await caller.call(fail, EmptyPayload())
        } throws: { ($0 as? IiiError)?.code == code }
    }

    @Test func anyOtherErrorIsInvocationFailed() async throws {
        struct Broken: Error {}
        let host = try await connect("swift-host")
        let caller = try await connect("swift-caller")
        defer { Task { await host.shutdown(); await caller.shutdown() } }
        let fail = id("broken")
        try host.register(fail) { _ in throw Broken() }
        try await waitForFunction(caller, fail)

        await #expect {
            let _: EmptyPayload = try await caller.call(fail, EmptyPayload())
        } throws: { ($0 as? IiiError)?.code == "invocation_failed" }
    }

    @Test func aCallResolvesInTheNamespaceItNames() async throws {
        let namespace = "swift-test-\(UUID().uuidString.prefix(8))"
        let host = try await connect("swift-host", namespace: namespace)
        let caller = try await connect("swift-caller")
        defer { Task { await host.shutdown(); await caller.shutdown() } }
        let add = id("add")
        try host.register(add) { (pair: Pair, _) in Sum(c: pair.a + pair.b) }
        try await waitForFunction(caller, add)

        let sum: Sum = try await caller.call(add, Pair(a: 40, b: 2), namespace: namespace)
        #expect(sum == Sum(c: 42))
        await #expect {
            let _: Sum = try await caller.call(add, Pair(a: 1, b: 1))
        } throws: { ($0 as? IiiError)?.code == "function_not_found" }
    }

    @Test func aSlowCallTimesOut() async throws {
        let host = try await connect("swift-host")
        let caller = try await connect("swift-caller")
        defer { Task { await host.shutdown(); await caller.shutdown() } }
        let slow = id("slow")
        try host.register(slow) { _ in
            try await Task.sleep(for: .seconds(2))
            return "null"
        }
        try await waitForFunction(caller, slow)

        await #expect {
            let _: EmptyPayload? = try await caller.call(slow, EmptyPayload(), timeout: .milliseconds(200))
        } throws: { ($0 as? IiiError)?.code == "TIMEOUT" }
    }

    @Test func aTriggeredEventReachesItsObserver() async throws {
        let emitter = try await connect("swift-emitter")
        let subscriber = try await connect("swift-subscriber")
        defer { Task { await emitter.shutdown(); await subscriber.shutdown() } }
        let event = id("on-order")
        let target = id("seen")
        try emitter.register(event) { invocation in invocation.payload() }

        let (seen, continuation) = AsyncStream.makeStream(of: String.self)
        try subscriber.register(target) { invocation in
            continuation.yield(invocation.payload())
            return "null"
        }
        try await waitForFunction(subscriber, event)
        let observer = try subscriber.observe(
            event, filters: #"{"input.kind": {"$eq": "order"}}"#, capture: [.input], target: target)
        try await observer.ready()

        try await subscriber.callVoid(event, ["kind": "other"])
        try await subscriber.callVoid(event, ["kind": "order"])
        var iterator = seen.makeAsyncIterator()
        let payload = try #require(await iterator.next())
        let observed = try JSONSerialization.jsonObject(with: Data(payload.utf8)) as? [String: Any]
        #expect((observed?["input"] as? [String: String]) == ["kind": "order"])
        try await observer.dispose()
    }

    @Test func bytesStreamToAnotherWorker() async throws {
        let host = try await connect("swift-host")
        let caller = try await connect("swift-caller")
        defer { Task { await host.shutdown(); await caller.shutdown() } }
        let count = id("count")
        try host.register(count) { (upload: Upload, _) in
            Count(bytes: try await host.reader(for: upload.body).readAll().count)
        }
        try await waitForFunction(caller, count)

        let pipe = try await caller.pipe()
        async let result: Count = caller.call(count, Upload(body: try pipe.input().ref()))
        let chunk = Data(repeating: 7, count: 64 * 1024)
        for _ in 0..<16 { try await pipe.output().write(data: chunk) }
        try await pipe.output().finish()
        #expect(try await result.bytes == 16 * 64 * 1024)
    }

    @Test func aHandlerReturnsAStream() async throws {
        let host = try await connect("swift-host")
        let caller = try await connect("swift-caller")
        defer { Task { await host.shutdown(); await caller.shutdown() } }
        let speak = id("speak")
        try host.register(speak) { (_: EmptyPayload, _) in
            let pipe = try await host.pipe()
            let output = pipe.output()
            Task {
                do {
                    for frame in ["a", "b", "c"] { try await output.write(data: Data(frame.utf8)) }
                    try await output.finish()
                } catch {
                    Issue.record(error)
                }
            }
            return Download(body: try pipe.input().ref())
        }
        try await waitForFunction(caller, speak)

        let download: Download = try await caller.call(speak, EmptyPayload())
        var received = Data()
        for try await frame in try caller.reader(for: download.body).frames {
            if case let .binary(data) = frame { received.append(data) }
        }
        #expect(String(decoding: received, as: UTF8.self) == "abc")
    }

    @Test func aCallFromAHandlerNamesItsCaller() async throws {
        let host = try await connect("swift-host")
        defer { Task { await host.shutdown() } }
        let inner = id("inner")
        let outer = id("outer")
        try host.register(inner) { invocation in invocation.caller() ?? "null" }
        struct Caller: Codable { let function_id: String? }
        // No `within`: the helper takes the running handler's invocation.
        try host.register(outer) { (_: EmptyPayload, _) in try await host.call(inner, EmptyPayload(), as: Caller.self) }
        try await waitForFunction(host, outer)
        let caller: Caller = try await host.call(outer, EmptyPayload())
        #expect(caller.function_id == outer)
    }

    @Test func tracesCrossTheEngine() async throws {
        let host = try await connect("swift-host")
        let relay = try await connect("swift-relay")
        let caller = try await connect("swift-caller")
        defer { Task { await host.shutdown(); await relay.shutdown(); await caller.shutdown() } }
        let inner = id("inner")
        let outer = id("outer")
        try host.register(inner) { (_: EmptyPayload, invocation) in invocation.traceparent() }
        // On another worker, so its nested call goes through the engine.
        try relay.register(outer) { (_: EmptyPayload, _) in
            try await relay.call(inner, EmptyPayload(), as: String?.self)
        }
        try await waitForFunction(caller, inner)
        try await waitForFunction(caller, outer)

        let traces = ["4bf92f3577b34da6a3ce929d0e0e4736", "0af7651916cd43dd8448eb211c80319c"]
        for (function, trace) in zip([inner, outer], traces) {
            let seen: String? = try await caller.call(
                function, EmptyPayload(), traceparent: "00-\(trace)-00f067aa0ba902b7-01")
            #expect(seen?.split(separator: "-").dropFirst().first.map(String.init) == trace)
        }
    }

    @Test func leavingFramesEarlyCancelsTheStream() async throws {
        let worker = try await connect("swift-streams")
        defer { Task { await worker.shutdown() } }
        let pipe = try await worker.pipe()
        let output = pipe.output()
        try await output.write(data: Data("first".utf8))
        for try await _ in pipe.input().frames { break }
        // The reader left: the writer's next writes fail once the engine closes it.
        var failed = false
        for _ in 0..<50 where !failed {
            do { try await output.write(data: Data("more".utf8)) } catch { failed = true }
            try await Task.sleep(for: .milliseconds(50))
        }
        #expect(failed)
    }

    @Test func registeringAnIdTwiceIsAnErrorNotACrash() async throws {
        let worker = try await connect("swift-twice")
        defer { Task { await worker.shutdown() } }
        let fn = id("twice")
        let first = try worker.register(fn) { _ in "null" }
        #expect(throws: IiiError.self) { try worker.register(fn) { _ in "null" } }
        first.unregister()
        try worker.register(fn) { _ in "null" }
    }

    @Test func anAbortedStreamFailsItsReader() async throws {
        let worker = try await connect("swift-streams")
        defer { Task { await worker.shutdown() } }
        let pipe = try await worker.pipe()
        try await pipe.output().write(data: Data("partial".utf8))
        try await pipe.output().abort(reason: "microphone unplugged")
        await #expect {
            _ = try await pipe.input().readAll()
        } throws: { ($0 as? IiiError)?.code == "STREAM_ABORTED" }
    }
}
