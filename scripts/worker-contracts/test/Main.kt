import dev.iii.sdk.III
import dev.iii.sdk.ffi.*
import generated.*

suspend fun main() {
    val worker = Worker()
    val output = ClipsOpen.call(worker, ClipsOpenInput("one"))
    check(output.audio.fixture && output.length == 9L)
    try {
        ClipsOpen.call(worker, ClipsOpenInput("absent"))
        error("expected failure")
    } catch (error: IiiException) {
        check(ClipsOpen.failure(error) == ClipsOpenFailure.CLIP_MISSING)
    }
    check(ClipsOpen.failure(IiiException("UNKNOWN")) == null)
    ClipsOnReady.observe(worker, "app::accept", ClipsOnReadyArgs("inbox"))
    val event = III.json.decodeFromString<ClipsOnReadyEvent>(
        """{"input":{"clip_id":"one","labels":["ready"]},"status":"success"}"""
    )
    check(event.input.clip_id == "one" && event.input.labels == listOf("ready"))
}
