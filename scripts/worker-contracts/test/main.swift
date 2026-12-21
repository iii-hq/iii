import Foundation
import III

let worker = Worker()
let output = try await ClipsOpen.call(worker, .init(clip_id: "one", preview: nil))
precondition(output.audio.fixture && output.length == 9)
do {
    _ = try await ClipsOpen.call(worker, .init(clip_id: "absent", preview: nil))
    fatalError("expected failure")
} catch {
    precondition(ClipsOpen.failure(error) == .CLIP_MISSING)
}
precondition(ClipsOpen.failure(CancellationError()) == nil)
_ = try ClipsOnReady.observe(worker, target: "app::accept", args: .init(folder: "inbox"))
func decodeEvent(_ source: String, _ namespace: String, _ status: String) throws -> ClipsOnReadyEvent {
    let data = Data(#"{"function_id":"\#(source)","namespace":"\#(namespace)","status":"\#(status)","input":{"clip_id":"one","labels":["ready"]}}"#.utf8)
    return try JSONDecoder().decode(ClipsOnReadyEvent.self, from: data)
}
let event = try decodeEvent("clips::on-ready", "default", "success")
precondition(event.input.clip_id == "one" && event.input.labels == ["ready"])
for (source, namespace, status) in [
    ("clips::other", "default", "success"),
    ("clips::on-ready", "other", "success"),
    ("clips::on-ready", "default", "error"),
] {
    do {
        _ = try decodeEvent(source, namespace, status)
        fatalError("unexpected event accepted")
    } catch Swift.DecodingError.dataCorrupted {}
}

// Swift considers K and the Kelvin sign equivalent. Engine route keys are byte-exact.
func decodeKey(_ source: String, _ namespace: String) throws -> ClipsKeyEvent {
    let data = Data(#"{"function_id":"\#(source)","namespace":"\#(namespace)","status":"success","input":"ready"}"#.utf8)
    return try JSONDecoder().decode(ClipsKeyEvent.self, from: data)
}
let key = try decodeKey("clips::Key", "Kit")
precondition(key.input == "ready")
for (source, namespace) in [("clips::\u{212A}ey", "Kit"), ("clips::Key", "\u{212A}it")] {
    do {
        _ = try decodeKey(source, namespace)
        fatalError("accepted a different route")
    } catch Swift.DecodingError.dataCorrupted {}
}
