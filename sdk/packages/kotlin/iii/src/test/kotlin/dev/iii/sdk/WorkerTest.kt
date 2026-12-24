package dev.iii.sdk

import dev.iii.sdk.ffi.IiiException
import dev.iii.sdk.ffi.StreamFrame
import dev.iii.sdk.ffi.Worker
import java.io.File
import java.util.UUID
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFailsWith
import kotlin.time.Duration.Companion.milliseconds
import kotlin.time.Duration.Companion.seconds
import kotlinx.coroutines.async
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import kotlinx.serialization.Serializable
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import kotlinx.serialization.json.put
import org.junit.Assume.assumeTrue

@Serializable data class Pair(val a: Int, val b: Int)

@Serializable data class Sum(val c: Int)

@Serializable data class Upload(val body: StreamRef)

@Serializable data class Download(val body: StreamRef)

@Serializable data class Count(val bytes: Int)

/** Unit tests: no engine needed. */
class WireTest {
    @Test
    fun streamRefsUseTheWireSpelling() {
        val wire = """{"channel_id":"c1","access_key":"k1","direction":"read"}"""
        val ref = III.json.decodeFromString<StreamRef>(wire)
        assertEquals(StreamRef("c1", "k1", StreamRef.Direction.READ), ref)
        assertEquals(wire, III.json.encodeToString(ref))
    }

    @Test
    fun aBlankNamespaceIsRefused() {
        assertFailsWith<IiiException> { III.connect("ws://127.0.0.1:1", namespace = " ") }
    }

    @Test
    fun defaultsAreSent() {
        @Serializable data class Query(val limit: Int = 10)
        assertEquals("""{"limit":10}""", III.json.encodeToString(Query()))
    }

    @Test
    fun badJsonIsAnIiiException() {
        assertFailsWith<IiiException.Json> { jsonOrFail { III.json.decodeFromString<Int>("{") } }
    }

    @Test
    fun errorsKeepTheirWireCode() {
        assertEquals("TIMEOUT", (IiiException.Remote("TIMEOUT", "", null) as IiiException).code)
        assertEquals(null, (IiiException.NotConnected() as IiiException).code)
    }
}

/**
 * Engine tests: they run when III_URL names a running engine, such as
 * `III_URL=ws://127.0.0.1:49134 ./gradlew test -Piii.hostLibDir=...`.
 */
class EngineTest {
    @Serializable private data class Order(val sku: String, val qty: Int)

    private fun fixture(name: String): JsonObject {
        val file = File(System.getProperty("iii.observeFixtures"), name)
        return III.json.parseToJsonElement(file.readText()).jsonObject
    }

    private val url = System.getenv("III_URL").orEmpty()

    private suspend fun connect(name: String, namespace: String? = null): Worker {
        val worker = III.connect(url, name = "$name-${UUID.randomUUID().toString().take(8)}", namespace = namespace)
        worker.waitUntilRegistered(10_000u)
        return worker
    }

    private fun id(name: String) = "kotlin-test-${UUID.randomUUID().toString().take(8)}::$name"

    /** Waits until [functionId] is registered (in any namespace: the engine's list has every one). */
    private suspend fun waitForFunction(worker: Worker, functionId: String) {
        repeat(50) {
            val list = worker.call("engine::functions::list", "{}", callOptions(namespace = "default"))
            if (list.contains("\"$functionId\"")) return
            delay(100)
        }
        error("$functionId was never registered")
    }

    private fun engine(body: suspend () -> Unit) {
        assumeTrue("III_URL is not set", url.isNotEmpty())
        runBlocking { withTimeout(30.seconds) { body() } }
    }

    @Test
    fun aCallReachesAnotherWorkersFunction() = engine {
        val host = connect("kotlin-host")
        val caller = connect("kotlin-caller")
        val add = id("add")
        host.registerTyped<Pair, Sum>(add) { pair, _ -> Sum(pair.a + pair.b) }
        waitForFunction(caller, add)

        assertEquals(Sum(5), caller.call<Pair, Sum>(add, Pair(2, 3)))
        host.shutdown()
        caller.shutdown()
    }

    @Test
    fun sharedInvocationPayloadSurvivesATypedHandler() = engine {
        val data = fixture("invokefunction-legacy.json").getValue("data")
        val host = connect("kotlin-host")
        val caller = connect("kotlin-caller")
        try {
            val echo = id("order")
            host.registerTyped<Order, Order>(echo) { order, _ -> order }
            waitForFunction(caller, echo)
            val result = caller.call(echo, data.toString(), callOptions())
            assertEquals(data, III.json.parseToJsonElement(result))
        } finally {
            host.shutdown()
            caller.shutdown()
        }
    }

    @Test
    fun aHandlersCodeReachesTheCaller() = engine {
        val host = connect("kotlin-host")
        val caller = connect("kotlin-caller")
        val fail = id("fail")
        val failure = fixture("invocationresult-matched-error.json").getValue("error").jsonObject
        val code = failure.getValue("code").jsonPrimitive.content
        val message = failure.getValue("message").jsonPrimitive.content
        host.register(fail) { throw IiiException.Remote(code, message, null) }
        waitForFunction(caller, fail)

        val error = assertFailsWith<IiiException> { caller.call<EmptyPayload, EmptyPayload>(fail, EmptyPayload()) }
        assertEquals(code, error.code)
        host.shutdown()
        caller.shutdown()
    }

    @Test
    fun anyOtherErrorIsInvocationFailed() = engine {
        val host = connect("kotlin-host")
        val caller = connect("kotlin-caller")
        val fail = id("broken")
        host.register(fail) { throw IllegalStateException("broken") }
        waitForFunction(caller, fail)

        val error = assertFailsWith<IiiException> { caller.call<EmptyPayload, EmptyPayload>(fail, EmptyPayload()) }
        assertEquals("invocation_failed", error.code)
        host.shutdown()
        caller.shutdown()
    }

    @Test
    fun aCallResolvesInTheNamespaceItNames() = engine {
        val namespace = "kotlin-test-${UUID.randomUUID().toString().take(8)}"
        val host = connect("kotlin-host", namespace)
        val caller = connect("kotlin-caller")
        val add = id("add")
        host.registerTyped<Pair, Sum>(add) { pair, _ -> Sum(pair.a + pair.b) }
        waitForFunction(caller, add)

        assertEquals(Sum(42), caller.call<Pair, Sum>(add, Pair(40, 2), namespace = namespace))
        val error = assertFailsWith<IiiException> { caller.call<Pair, Sum>(add, Pair(1, 1)) }
        assertEquals("function_not_found", error.code)
        host.shutdown()
        caller.shutdown()
    }

    @Test
    fun aSlowCallTimesOut() = engine {
        val host = connect("kotlin-host")
        val caller = connect("kotlin-caller")
        val slow = id("slow")
        host.register(slow) {
            delay(2.seconds)
            "null"
        }
        waitForFunction(caller, slow)

        val error = assertFailsWith<IiiException> { caller.call<EmptyPayload, EmptyPayload?>(slow, EmptyPayload(), timeout = 200.milliseconds) }
        assertEquals("TIMEOUT", error.code)
        host.shutdown()
        caller.shutdown()
    }

    @Test
    fun aTriggeredEventReachesItsObserver() = engine {
        val emitter = connect("kotlin-emitter")
        val subscriber = connect("kotlin-subscriber")
        val event = id("on-order")
        val target = id("seen")
        emitter.register(event) { it.payload() }
        val seen = Channel<String>(Channel.UNLIMITED)
        subscriber.register(target) {
            seen.send(it.payload())
            "null"
        }
        waitForFunction(subscriber, event)
        val observer =
            subscriber.observe(
                event,
                target,
                filters = buildJsonObject { put("input.kind", buildJsonObject { put("\$eq", "order") }) },
                capture = listOf(Capture.INPUT),
            )
        observer.ready()

        subscriber.callVoid(event, mapOf("kind" to "other"))
        subscriber.callVoid(event, mapOf("kind" to "order"))
        val observed = III.json.parseToJsonElement(seen.receive()).jsonObject
        assertEquals(JsonObject(mapOf("kind" to JsonPrimitive("order"))), observed["input"])
        observer.dispose()
        emitter.shutdown()
        subscriber.shutdown()
    }

    @Test
    fun bytesStreamToAnotherWorker() = engine {
        val host = connect("kotlin-host")
        val caller = connect("kotlin-caller")
        val count = id("count")
        host.registerTyped<Upload, Count>(count) { upload, _ -> Count(host.reader(upload.body).readAll().size) }
        waitForFunction(caller, count)

        val pipe = caller.pipe()
        coroutineScope {
            val result = async { caller.call<Upload, Count>(count, Upload(pipe.input().ref())) }
            val chunk = ByteArray(64 * 1024) { 7 }
            repeat(16) { pipe.output().write(chunk) }
            pipe.output().finish()
            assertEquals(16 * 64 * 1024, result.await().bytes)
        }
        host.shutdown()
        caller.shutdown()
    }

    @Test
    fun aHandlerReturnsAStream() = engine {
        val host = connect("kotlin-host")
        val caller = connect("kotlin-caller")
        val speak = id("speak")
        host.registerTyped<EmptyPayload, Download>(speak) { _, _ ->
            val pipe = host.pipe()
            val output = pipe.output()
            kotlinx.coroutines.CoroutineScope(kotlinx.coroutines.Dispatchers.Default).launch {
                for (frame in listOf("a", "b", "c")) output.write(frame.encodeToByteArray())
                output.finish()
            }
            Download(pipe.input().ref())
        }
        waitForFunction(caller, speak)

        val download = caller.call<EmptyPayload, Download>(speak, EmptyPayload())
        val received = StringBuilder()
        caller.reader(download.body).frames.collect { frame ->
            if (frame is StreamFrame.Binary) received.append(frame.data.decodeToString())
        }
        assertEquals("abc", received.toString())
        host.shutdown()
        caller.shutdown()
    }

    @Test
    fun aCallFromAHandlerNamesItsCaller() = engine {
        val host = connect("kotlin-host")
        val inner = id("inner")
        val outer = id("outer")
        host.register(inner) { it.caller() ?: "null" }
        host.register(outer) { host.call<EmptyPayload, kotlinx.serialization.json.JsonElement>(inner, EmptyPayload()).toString() }
        waitForFunction(host, outer)
        val caller = host.call(outer, "{}", callOptions())
        kotlin.test.assertTrue(caller.contains(outer), caller)
        host.shutdown()
    }

    @Test
    fun tracesCrossTheEngine() = engine {
        val host = connect("kotlin-host")
        val relay = connect("kotlin-relay")
        val caller = connect("kotlin-caller")
        val inner = id("inner")
        val outer = id("outer")
        host.registerTyped<EmptyPayload, String?>(inner) { _, invocation -> invocation.traceparent() }
        // On another worker, so its nested call goes through the engine.
        relay.registerTyped<EmptyPayload, String?>(outer) { _, _ -> relay.call(inner, EmptyPayload()) }
        waitForFunction(caller, inner)
        waitForFunction(caller, outer)

        val traces = mapOf(inner to "4bf92f3577b34da6a3ce929d0e0e4736", outer to "0af7651916cd43dd8448eb211c80319c")
        for ((function, trace) in traces) {
            val seen = caller.call<EmptyPayload, String?>(function, EmptyPayload(), traceparent = "00-$trace-00f067aa0ba902b7-01")
            assertEquals(trace, seen?.split("-")?.get(1))
        }
        host.shutdown()
        relay.shutdown()
        caller.shutdown()
    }

    @Test
    fun leavingFramesEarlyCancelsTheStream() = engine {
        val worker = connect("kotlin-streams")
        val pipe = worker.pipe()
        val output = pipe.output()
        output.write("first".encodeToByteArray())
        pipe.input().frames.first()
        // The reader left: the writer's next writes fail once the engine closes it.
        var failed = false
        repeat(50) {
            if (!failed) {
                try {
                    output.write("more".encodeToByteArray())
                } catch (error: IiiException) {
                    failed = true
                }
                delay(50)
            }
        }
        kotlin.test.assertTrue(failed)
        worker.shutdown()
    }

    @Test
    fun registeringAnIdTwiceIsAnErrorNotACrash() = engine {
        val worker = connect("kotlin-twice")
        val fn = id("twice")
        val first = worker.register(fn) { "null" }
        assertFailsWith<IiiException> { worker.register(fn) { "null" } }
        first.unregister()
        worker.register(fn) { "null" }
        worker.shutdown()
    }

    @Test
    fun anAbortedStreamFailsItsReader() = engine {
        val worker = connect("kotlin-streams")
        val pipe = worker.pipe()
        pipe.output().write("partial".encodeToByteArray())
        pipe.output().abort("microphone unplugged")
        val error = assertFailsWith<IiiException> { pipe.input().readAll() }
        assertEquals("STREAM_ABORTED", error.code)
        worker.shutdown()
    }
}
