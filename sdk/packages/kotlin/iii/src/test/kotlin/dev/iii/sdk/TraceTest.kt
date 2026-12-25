package dev.iii.sdk

import dev.iii.sdk.ffi.Worker
import java.util.concurrent.CopyOnWriteArrayList
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.time.Duration.Companion.seconds
import kotlinx.coroutines.async
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.delay
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import okhttp3.Response
import okhttp3.WebSocket
import okhttp3.WebSocketListener
import okhttp3.mockwebserver.Dispatcher
import okhttp3.mockwebserver.MockResponse
import okhttp3.mockwebserver.MockWebServer
import okhttp3.mockwebserver.RecordedRequest

private const val FIRST = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"
private const val SECOND = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01"
private const val THIRD = "00-11111111111111111111111111111111-2222222222222222-01"

private fun JsonObject.text(key: String): String? = this[key]?.jsonPrimitive?.content

private fun traceId(traceparent: String?): String? = traceparent?.split("-")?.get(1)

/** Plays the engine's part on loopback: records the worker's frames and sends the ones a test gives it. */
private class Loopback : AutoCloseable {
    private val sockets = CopyOnWriteArrayList<WebSocket>()
    private val frames = CopyOnWriteArrayList<JsonObject>()
    private val server = MockWebServer()

    init {
        val listener =
            object : WebSocketListener() {
                override fun onOpen(webSocket: WebSocket, response: Response) {
                    sockets += webSocket
                }

                override fun onMessage(webSocket: WebSocket, text: String) {
                    frames += III.json.parseToJsonElement(text).jsonObject
                }

                override fun onClosing(webSocket: WebSocket, code: Int, reason: String) {
                    webSocket.close(1000, null)
                }
            }
        // The worker opens two connections: its own and the telemetry's.
        server.dispatcher =
            object : Dispatcher() {
                override fun dispatch(request: RecordedRequest) = MockResponse().withWebSocketUpgrade(listener)
            }
        server.start()
    }

    val url = "ws://127.0.0.1:${server.port}"

    fun send(json: String) = sockets.forEach { it.send(json) }

    fun answer(call: JsonObject) =
        send(
            """{"type":"invocationresult","invocation_id":${call["invocation_id"]},"function_id":${call["function_id"]},"result":{}}""",
        )

    fun invoke(functionId: String, input: String, invocation: String, traceparent: String) =
        send(
            """{"type":"invokefunction","function_id":"$functionId","data":"$input","invocation_id":"$invocation","traceparent":"$traceparent"}""",
        )

    suspend fun frame(matches: (JsonObject) -> Boolean): JsonObject {
        while (true) {
            frames.firstOrNull(matches)?.let { return it }
            delay(10)
        }
    }

    suspend fun call(functionId: String) =
        frame { it.text("type") == "invokefunction" && it.text("function_id") == functionId }

    override fun close() = server.shutdown()
}

/** The trace context of calls, asserted on the frames a worker sends to a loopback WebSocket. */
class TraceTest {
    private fun worker(body: suspend (Worker, Loopback) -> Unit) = runBlocking {
        Loopback().use { loopback ->
            val worker = III.connect(loopback.url, name = "kotlin-trace")
            try {
                withTimeout(30.seconds) {
                    loopback.call("engine::workers::register")
                    loopback.send(
                        """{"type":"workerregistered","worker_id":"w-1","reattach_token":"t","features":["observe.v1"]}""",
                    )
                    worker.waitUntilRegistered(5_000u)
                    body(worker, loopback)
                }
            } finally {
                worker.shutdown()
            }
        }
    }

    @Test
    fun interleavedCoroutinesKeepTheirOwnParents() = worker { worker, loopback ->
        coroutineScope {
            suspend fun call(id: String, traceparent: String?) =
                worker.call<EmptyPayload, EmptyPayload>(id, EmptyPayload(), traceparent = traceparent)

            val cancelled = async { call("app::cancelled", THIRD) }
            val answered =
                listOf(
                    async { call("app::first", FIRST) },
                    async { call("app::second", SECOND) },
                    async { call("app::none", null) },
                )
            // Every call is in flight before one is cancelled or answered.
            val calls = listOf("app::first", "app::second", "app::none").map { loopback.call(it) }
            assertEquals(listOf(FIRST, SECOND, null), calls.map { it.text("traceparent") })
            assertEquals(THIRD, loopback.call("app::cancelled").text("traceparent"))

            cancelled.cancelAndJoin()
            worker.callVoid("app::void", EmptyPayload(), traceparent = SECOND)
            worker.callVoid("app::void-none", EmptyPayload())
            assertEquals(SECOND, loopback.call("app::void").text("traceparent"))
            assertEquals(null, loopback.call("app::void-none").text("traceparent"))

            calls.reversed().forEach { loopback.answer(it) }
            answered.forEach { it.await() }
        }
    }

    @Test
    fun interleavedHandlersKeepTheirCallersTraces() = worker { worker, loopback ->
        worker.registerTyped<String, EmptyPayload>("app::handler") { name, invocation ->
            worker.call<EmptyPayload, EmptyPayload>("app::typed-$name", EmptyPayload())
            worker.callVoid("app::void-$name", EmptyPayload())
            worker.enqueue("app::enqueue-$name", "{}", "jobs", callOptions(within = invocation))
            EmptyPayload()
        }
        loopback.frame { it.text("type") == "registerfunction" && it.text("id") == "app::handler" }
        loopback.invoke("app::handler", "a", "5e7a9c1b-2d4f-4b6a-8c0e-1f3a5c7e9b21", FIRST)
        loopback.invoke("app::handler", "b", "5e7a9c1b-2d4f-4b6a-8c0e-1f3a5c7e9b22", SECOND)

        // Both handlers wait for their first call; the second goes on first.
        val typed = listOf("a", "b").associateWith { loopback.call("app::typed-$it") }
        for ((name, parent) in listOf("b" to SECOND, "a" to FIRST)) {
            val call = typed.getValue(name)
            loopback.answer(call)
            val void = loopback.call("app::void-$name")
            val enqueued = loopback.call("app::enqueue-$name")
            loopback.answer(enqueued)
            for (frame in listOf(call, void, enqueued)) {
                assertEquals(traceId(parent), traceId(frame.text("traceparent")))
                assertEquals("app::handler", frame["caller"]?.jsonObject?.text("function_id"))
            }
        }
    }
}
