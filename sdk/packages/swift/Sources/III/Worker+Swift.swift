import Foundation

/// What an observer's target receives, and with it which outcomes fire it.
public enum Capture: String, Sendable, CaseIterable {
    /// The call's input; fires on success.
    case input
    /// The call's result; fires on success.
    case output
    /// The call's error; fires on error.
    case error
    /// Who made the call.
    case caller
    /// The call's metadata.
    case metadata
}

extension IiiError {
    /// The wire code: `TIMEOUT`, `function_not_found`, `STREAM_CLOSED`, a
    /// handler's own code, and so on. `nil` for errors that have none.
    public var code: String? {
        switch self {
        case let .Remote(code, _, _), let .Stream(code, _), let .RegistrationRejected(code, _, _, _, _):
            code
        case .NotConnected, .Json, .Other:
            nil
        }
    }
}

public extension Worker {
    /// Connects to the engine at `url`, such as `ws://127.0.0.1:49134`, and
    /// returns at once. The worker connects in the background, reconnects on
    /// its own and registers its functions and observers again each time,
    /// until `shutdown()`. Throws only for a blank `namespace`.
    ///
    /// - Parameters:
    ///   - name: Shown in the console. To reclaim a suspended observer after
    ///     relaunch, reuse its ID, worker name and namespace.
    ///   - namespace: Where the worker, its functions and its calls live.
    ///   - headers: Sent with the WebSocket handshake, such as `Authorization`.
    static func connect(
        url: String,
        name: String? = nil,
        namespace: String? = nil,
        description: String? = nil,
        headers: [String: String] = [:]
    ) throws -> Worker {
        try connect(
            url: url,
            options: WorkerOptions(
                name: name,
                namespace: namespace,
                description: description,
                headers: headers,
                runtime: "swift"
            )
        )
    }

    /// Registers a function that takes and returns JSON text.
    @discardableResult
    func register(
        _ functionId: String,
        description: String? = nil,
        requestFormat: String? = nil,
        responseFormat: String? = nil,
        handler: @escaping @Sendable (Invocation) async throws -> String
    ) throws -> FunctionRegistration {
        try registerFunction(
            functionId: functionId,
            options: FunctionOptions(
                description: description,
                requestFormat: requestFormat,
                responseFormat: responseFormat
            ),
            handler: ClosureHandler(body: handler)
        )
    }

    /// Registers a function whose input and result are `Codable`.
    @discardableResult
    func register<Input: Decodable, Output: Encodable>(
        _ functionId: String,
        description: String? = nil,
        requestFormat: String? = nil,
        responseFormat: String? = nil,
        handler: @escaping @Sendable (Input, Invocation) async throws -> Output
    ) throws -> FunctionRegistration {
        try register(
            functionId,
            description: description,
            requestFormat: requestFormat,
            responseFormat: responseFormat
        ) { invocation in
            let input = try JSON.decode(Input.self, from: invocation.payload())
            return try JSON.encode(try await handler(input, invocation))
        }
    }

    /// Calls a function and decodes its result.
    ///
    /// - Parameters:
    ///   - namespace: Where `functionId` is looked up. `nil`: this worker's.
    ///   - timeout: Fails with code `TIMEOUT` after this long. `nil`: 30 s.
    ///   - within: The invocation the call is made from. Inside a handler it
    ///     defaults to that handler's, so the call names it as its caller,
    ///     joins its trace, and the engine's loop guard sees the chain.
    ///   - traceparent: The W3C `traceparent` of the app's span the call
    ///     belongs to. `nil`: the trace of `within`, if any.
    func call<Output: Decodable>(
        _ functionId: String,
        _ input: some Encodable,
        namespace: String? = nil,
        timeout: Duration? = nil,
        metadata: String? = nil,
        within: Invocation? = Invocation.current,
        traceparent: String? = nil,
        as _: Output.Type = Output.self
    ) async throws -> Output {
        let result = try await call(
            functionId: functionId,
            payload: try JSON.encode(input),
            options: CallOptions(
                namespace: namespace,
                timeoutMs: timeout.map(\.milliseconds),
                metadata: metadata,
                within: within,
                traceparent: traceparent
            )
        )
        return try JSON.decode(Output.self, from: result)
    }

    /// Calls a function without waiting for it (fire-and-forget). Emitting
    /// an event is a void call of the function its observers observe.
    func callVoid(
        _ functionId: String,
        _ input: some Encodable,
        namespace: String? = nil,
        metadata: String? = nil,
        within: Invocation? = Invocation.current,
        traceparent: String? = nil
    ) async throws {
        try await callVoid(
            functionId: functionId,
            payload: try JSON.encode(input),
            options: CallOptions(
                namespace: namespace, metadata: metadata, within: within, traceparent: traceparent)
        )
    }

    /// Runs `target` whenever `functionId` runs: this is how a worker
    /// subscribes to an event. `filters` is JSON, such as
    /// `{"input.topic": {"$eq": "orders"}}`.
    @discardableResult
    func observe(
        _ functionId: String,
        namespace: String? = nil,
        filters: String? = nil,
        args: String? = nil,
        capture: [Capture]? = nil,
        target: String,
        options: ObserveOptions = ObserveOptions()
    ) throws -> Observer {
        try observe(
            source: ObserveSource(
                functionId: functionId,
                namespace: namespace,
                args: args,
                filters: filters,
                capture: capture?.map(\.rawValue)
            ),
            targetFunctionId: target,
            options: options
        )
    }
}

public extension Invocation {
    /// The invocation whose handler is running on this task, if any. The
    /// `call` and `callVoid` helpers default their `within` to it.
    @TaskLocal static var current: Invocation?

    /// The input, decoded.
    func payload<T: Decodable>(as _: T.Type = T.self) throws -> T {
        try JSON.decode(T.self, from: payload())
    }
}

public extension Observer {
    /// Calls `body` on every state change, on a thread of the SDK's own,
    /// until the returned subscription's `unsubscribe()`. Releasing the
    /// subscription does not stop the listener.
    func onStateChange(
        _ body: @escaping @Sendable (ObserverState, ObserverReason?) -> Void
    ) -> ObserverSubscription {
        onStateChange(listener: ClosureStateListener(body: body))
    }
}

public extension StreamReader {
    /// Every frame until the writer closes the stream, read one at a time as
    /// the loop asks for it, so a slow consumer slows the writer down.
    /// Leaving the loop early, or cancelling its task, cancels the stream as
    /// `cancel()` does: the writer sees the reader leave.
    var frames: StreamFrames { StreamFrames(reader: self) }
}

/// The frames of a `StreamReader`, as an `AsyncSequence`.
public struct StreamFrames: AsyncSequence, Sendable {
    public typealias Element = StreamFrame

    let reader: StreamReader

    public func makeAsyncIterator() -> Iterator {
        Iterator(state: State(reader: reader))
    }

    public struct Iterator: AsyncIteratorProtocol {
        let state: State

        public mutating func next() async throws -> StreamFrame? {
            try await state.next()
        }
    }

    /// Cancels the reader when the loop is left before the stream ended.
    final class State: @unchecked Sendable {
        let reader: StreamReader
        private let lock = NSLock()
        private var ended = false

        init(reader: StreamReader) { self.reader = reader }

        func next() async throws -> StreamFrame? {
            let reader = self.reader
            do {
                let frame = try await withTaskCancellationHandler {
                    try await reader.next()
                } onCancel: {
                    Task { await reader.cancel() }
                }
                if frame == nil { markEnded() }
                return frame
            } catch {
                markEnded()
                throw error
            }
        }

        private func markEnded() {
            lock.lock()
            ended = true
            lock.unlock()
        }

        deinit {
            lock.lock()
            let ended = self.ended
            lock.unlock()
            if !ended {
                let reader = self.reader
                Task { await reader.cancel() }
            }
        }
    }
}

private final class ClosureHandler: FunctionHandler {
    let body: @Sendable (Invocation) async throws -> String

    init(body: @escaping @Sendable (Invocation) async throws -> String) {
        self.body = body
    }

    func handle(invocation: Invocation) async throws -> String {
        do {
            return try await Invocation.$current.withValue(invocation) {
                try await body(invocation)
            }
        } catch let error as IiiError {
            throw error
        } catch {
            throw IiiError.Other(detail: String(describing: error))
        }
    }
}

private final class ClosureStateListener: ObserverStateListener {
    let body: @Sendable (ObserverState, ObserverReason?) -> Void

    init(body: @escaping @Sendable (ObserverState, ObserverReason?) -> Void) {
        self.body = body
    }

    func onStateChange(state: ObserverState, reason: ObserverReason?) {
        body(state, reason)
    }
}

/// The JSON the helpers use: dates as ISO 8601, which every SDK reads. A
/// value that does not encode or decode fails with `IiiError.Json`.
enum JSON {
    static func encode(_ value: some Encodable) throws -> String {
        let encoder = JSONEncoder()
        encoder.dateEncodingStrategy = .iso8601
        do {
            return String(decoding: try encoder.encode(value), as: UTF8.self)
        } catch {
            throw IiiError.Json(detail: String(describing: error))
        }
    }

    static func decode<T: Decodable>(_: T.Type, from text: String) throws -> T {
        let decoder = JSONDecoder()
        decoder.dateDecodingStrategy = .custom(date)
        do {
            return try decoder.decode(T.self, from: Data(text.utf8))
        } catch {
            throw IiiError.Json(detail: String(describing: error))
        }
    }

    /// An ISO 8601 date with or without fractional seconds. JavaScript's
    /// `toISOString()` always writes them, and the `.iso8601` strategy
    /// refuses them on macOS 14 and iOS 17.
    @Sendable private static func date(from decoder: any Decoder) throws -> Date {
        let container = try decoder.singleValueContainer()
        let text = try container.decode(String.self)
        for fractions in [true, false] {
            let style = Date.ISO8601FormatStyle(includingFractionalSeconds: fractions)
            if let date = try? style.parse(text) { return date }
        }
        throw DecodingError.dataCorruptedError(
            in: container, debugDescription: "Expected a date in ISO 8601 format")
    }
}

/// A payload or result with nothing in it. It encodes as `{}` and decodes
/// from anything, `null` included, so `let _: EmptyPayload = try await
/// call(...)` works for a function that returns nothing. (Not `Empty`:
/// Combine has that name.)
public struct EmptyPayload: Codable, Sendable, Hashable {
    public init() {}

    public init(from _: Decoder) throws {}

    public func encode(to encoder: Encoder) throws {
        _ = encoder.container(keyedBy: NoKeys.self)
    }

    private enum NoKeys: CodingKey {}
}

extension Duration {
    /// Whole milliseconds, clamped to `0...UInt64.max`.
    var milliseconds: UInt64 {
        let (seconds, attoseconds) = components
        guard seconds >= 0 else { return 0 }
        let (whole, overflow) = UInt64(seconds).multipliedReportingOverflow(by: 1000)
        if overflow { return .max }
        let (total, carry) = whole.addingReportingOverflow(UInt64(max(0, attoseconds)) / 1_000_000_000_000_000)
        return carry ? .max : total
    }
}

/// The JSON a payload carries for one end of a stream. Put it in a
/// `Codable` payload or result; the worker that receives it opens the end.
public struct StreamRef: Codable, Sendable, Hashable {
    public enum Direction: String, Codable, Sendable {
        /// An end to read: open it with `Worker.reader(for:)`.
        case read
        /// An end to write: open it with `Worker.writer(for:)`.
        case write
    }

    public let channelId: String
    public let accessKey: String
    public let direction: Direction

    enum CodingKeys: String, CodingKey {
        case channelId = "channel_id"
        case accessKey = "access_key"
        case direction
    }
}

public extension Worker {
    /// The read end `ref` stands for.
    func reader(for ref: StreamRef) throws -> StreamReader {
        try streamReader(streamRef: JSON.encode(ref))
    }

    /// The write end `ref` stands for.
    func writer(for ref: StreamRef) throws -> StreamWriter {
        try streamWriter(streamRef: JSON.encode(ref))
    }
}

public extension StreamReader {
    /// This end's ref, to send in a payload or a result.
    func ref() throws -> StreamRef {
        try JSON.decode(StreamRef.self, from: toJson())
    }
}

public extension StreamWriter {
    /// This end's ref, to send in a payload.
    func ref() throws -> StreamRef {
        try JSON.decode(StreamRef.self, from: toJson())
    }
}
