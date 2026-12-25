// A worker that registers a function, calls it, observes it and streams
// bytes through a pipe. Run an engine first (`iii`), then:
//
//   swift run iii-example            # III_URL defaults to ws://127.0.0.1:49134
import Foundation
import III

struct Greeting: Codable { let name: String }
struct Reply: Codable { let message: String }
struct Upload: Codable { let body: StreamRef }
struct Count: Codable { let bytes: Int }

let url = ProcessInfo.processInfo.environment["III_URL"] ?? "ws://127.0.0.1:49134"
let worker = try Worker.connect(url: url, name: "swift-example", description: "The Swift SDK's example")
try await worker.waitUntilRegistered(timeoutMs: 10_000)

// 1. A function: anyone on the engine can now call swift-example::greet.
try worker.register("swift-example::greet", description: "Greets someone") { (input: Greeting, _) in
    Reply(message: "Hello, \(input.name)!")
}

// 2. An observer: swift-example::on-greet runs after every greeting.
try worker.register("swift-example::on-greet") { invocation in
    print("observed:", invocation.payload())
    return "null"
}
let observer = try worker.observe("swift-example::greet", capture: [.input, .output], target: "swift-example::on-greet")
try await observer.ready()

// 3. A call, as any worker would make it.
let reply: Reply = try await worker.call("swift-example::greet", Greeting(name: "iii"))
print(reply.message)

// 4. A stream: send bytes to a function through a pipe.
try worker.register("swift-example::count") { (upload: Upload, _) in
    let reader = try worker.reader(for: upload.body)
    return Count(bytes: try await reader.readAll().count)
}
let pipe = try await worker.pipe()
async let count: Count = worker.call("swift-example::count", Upload(body: try pipe.input().ref()))
for chunk in ["one ", "two ", "three"] {
    try await pipe.output().write(data: Data(chunk.utf8))
}
try await pipe.output().finish()
print("streamed \(try await count.bytes) bytes")

try await observer.dispose()
await worker.shutdown()
