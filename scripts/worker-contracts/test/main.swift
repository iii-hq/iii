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
let data = Data(#"{"input":{"clip_id":"one","labels":["ready"]},"status":"success"}"#.utf8)
let event = try JSONDecoder().decode(ClipsOnReadyEvent.self, from: data)
precondition(event.input.clip_id == "one" && event.input.labels == ["ready"])
