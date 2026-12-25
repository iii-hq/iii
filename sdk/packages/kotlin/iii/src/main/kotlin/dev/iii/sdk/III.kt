package dev.iii.sdk

import dev.iii.sdk.ffi.CallOptions
import dev.iii.sdk.ffi.FunctionHandler
import dev.iii.sdk.ffi.FunctionOptions
import dev.iii.sdk.ffi.FunctionRegistration
import dev.iii.sdk.ffi.IiiException
import dev.iii.sdk.ffi.Invocation
import dev.iii.sdk.ffi.ObserveOptions
import dev.iii.sdk.ffi.ObserveSource
import dev.iii.sdk.ffi.Observer
import dev.iii.sdk.ffi.ObserverReason
import dev.iii.sdk.ffi.ObserverState
import dev.iii.sdk.ffi.ObserverStateListener
import dev.iii.sdk.ffi.StreamFrame
import dev.iii.sdk.ffi.StreamReader
import dev.iii.sdk.ffi.StreamWriter
import dev.iii.sdk.ffi.Worker
import dev.iii.sdk.ffi.WorkerOptions
import dev.iii.sdk.ffi.ObserverSubscription
import kotlin.coroutines.AbstractCoroutineContextElement
import kotlin.coroutines.CoroutineContext
import kotlin.coroutines.cancellation.CancellationException
import kotlin.coroutines.coroutineContext
import kotlin.time.Duration
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.flow
import kotlinx.coroutines.withContext
import kotlinx.serialization.SerialName
import kotlinx.serialization.Serializable
import kotlinx.serialization.SerializationException
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonElement

/** Entry point of the iii SDK for Kotlin. */
object III {
    /**
     * The JSON the typed helpers use. Unknown keys are ignored, and defaults are sent: the
     * function on the other end may not be written in Kotlin.
     */
    val json: Json = Json {
        ignoreUnknownKeys = true
        explicitNulls = false
        encodeDefaults = true
    }

    /**
     * Connects to the engine at [url], such as `ws://127.0.0.1:49134`, and returns at once. The
     * worker connects in the background, reconnects on its own and registers its functions and
     * observers again each time, until `shutdown()`. Throws [IiiException] only for a blank
     * [namespace].
     *
     * @param name shown in the console. To reclaim a suspended observer after relaunch, reuse its
     *   ID, worker name and namespace.
     * @param namespace where the worker, its functions and its calls live.
     * @param headers sent with the WebSocket handshake, such as `Authorization`.
     */
    fun connect(
        url: String,
        name: String? = null,
        namespace: String? = null,
        description: String? = null,
        headers: Map<String, String> = emptyMap(),
    ): Worker =
        Worker.connect(
            url,
            WorkerOptions(
                name = name,
                namespace = namespace,
                description = description,
                headers = headers,
                runtime = "kotlin",
            ),
        )
}

/** A payload with nothing in it: encodes as `{}`. */
@Serializable class EmptyPayload

/**
 * The invocation whose handler is running in this coroutine. The [call] and [callVoid] helpers
 * default their `within` to it, so a call made from a handler names that handler as its caller.
 */
class CurrentInvocation(val invocation: Invocation) : AbstractCoroutineContextElement(Key) {
    companion object Key : CoroutineContext.Key<CurrentInvocation>
}

/** The invocation whose handler is running in this coroutine, if any. */
suspend fun currentInvocation(): Invocation? = coroutineContext[CurrentInvocation]?.invocation

/** Encodes or decodes with [III.json]; a value that does not fit fails with `IiiException.Json`. */
@PublishedApi
internal inline fun <T> jsonOrFail(block: () -> T): T =
    try {
        block()
    } catch (error: SerializationException) {
        throw IiiException.Json(error.message ?: error.toString())
    } catch (error: IllegalArgumentException) {
        throw IiiException.Json(error.message ?: error.toString())
    }

/** What an observer's target receives, and with it which outcomes fire it. */
enum class Capture(val wire: String) {
    /** The call's input; fires on success. */
    INPUT("input"),
    /** The call's result; fires on success. */
    OUTPUT("output"),
    /** The call's error; fires on error. */
    ERROR("error"),
    /** Who made the call. */
    CALLER("caller"),
    /** The call's metadata. */
    METADATA("metadata"),
}

/** The wire code: `TIMEOUT`, `function_not_found`, `STREAM_CLOSED`, a handler's own code. */
val IiiException.code: String?
    get() =
        when (this) {
            is IiiException.Remote -> code
            is IiiException.Stream -> code
            is IiiException.RegistrationRejected -> code
            else -> null
        }

/** Registers a function that takes and returns JSON text. */
fun Worker.register(
    functionId: String,
    description: String? = null,
    requestFormat: String? = null,
    responseFormat: String? = null,
    handler: suspend (Invocation) -> String,
): FunctionRegistration =
    registerFunction(
        functionId,
        FunctionOptions(
            description = description,
            requestFormat = requestFormat,
            responseFormat = responseFormat,
        ),
        LambdaHandler(handler),
    )

/** Registers a function whose input and result are `@Serializable`. */
inline fun <reified I, reified O> Worker.registerTyped(
    functionId: String,
    description: String? = null,
    requestFormat: String? = null,
    responseFormat: String? = null,
    noinline handler: suspend (I, Invocation) -> O,
): FunctionRegistration =
    register(functionId, description, requestFormat, responseFormat) { invocation ->
        val input = jsonOrFail { III.json.decodeFromString<I>(invocation.payload()) }
        val output = handler(input, invocation)
        jsonOrFail { III.json.encodeToString(output) }
    }

/** The options of a call. */
fun callOptions(
    namespace: String? = null,
    timeout: Duration? = null,
    metadata: JsonElement? = null,
    within: Invocation? = null,
    traceparent: String? = null,
): CallOptions =
    CallOptions(
        namespace = namespace,
        timeoutMs = timeout?.inWholeMilliseconds?.coerceAtLeast(0)?.toULong(),
        metadata = metadata?.toString(),
        within = within,
        traceparent = traceparent,
    )

/**
 * Calls a function and decodes its result.
 *
 * @param namespace where [functionId] is looked up. `null`: this worker's.
 * @param timeout fails with code `TIMEOUT` after this long. `null`: 30 s.
 * @param within the invocation the call is made from. `null` (the default) means the running
 *   handler's, if any, so a call from a handler names it as its caller, joins its trace, and the
 *   engine's loop guard sees the chain.
 * @param traceparent the W3C `traceparent` of the app's span the call belongs to. `null`: the trace
 *   of [within], if any.
 */
suspend inline fun <reified I, reified O> Worker.call(
    functionId: String,
    input: I,
    namespace: String? = null,
    timeout: Duration? = null,
    metadata: JsonElement? = null,
    within: Invocation? = null,
    traceparent: String? = null,
): O {
    val payload = jsonOrFail { III.json.encodeToString(input) }
    val result =
        call(
            functionId,
            payload,
            callOptions(namespace, timeout, metadata, within ?: currentInvocation(), traceparent),
        )
    return jsonOrFail { III.json.decodeFromString<O>(result) }
}

/**
 * Calls a function without waiting for it (fire-and-forget). Emitting an event is a void call of
 * the function its observers observe.
 */
suspend inline fun <reified I> Worker.callVoid(
    functionId: String,
    input: I,
    namespace: String? = null,
    metadata: JsonElement? = null,
    within: Invocation? = null,
    traceparent: String? = null,
) {
    val payload = jsonOrFail { III.json.encodeToString(input) }
    callVoid(
        functionId,
        payload,
        callOptions(namespace, null, metadata, within ?: currentInvocation(), traceparent),
    )
}

/**
 * Runs [target] whenever [functionId] runs: this is how a worker subscribes to an event.
 * [filters] is JSON, such as `{"input.topic": {"$eq": "orders"}}`.
 */
fun Worker.observe(
    functionId: String,
    target: String,
    namespace: String? = null,
    filters: JsonElement? = null,
    args: JsonElement? = null,
    capture: List<Capture>? = null,
    options: ObserveOptions = ObserveOptions(),
): Observer =
    observe(
        ObserveSource(
            functionId = functionId,
            namespace = namespace,
            args = args?.toString(),
            filters = filters?.toString(),
            capture = capture?.map { it.wire },
        ),
        target,
        options,
    )

/** The input, decoded. */
inline fun <reified T> Invocation.payloadAs(): T = jsonOrFail { III.json.decodeFromString(payload()) }

/**
 * Calls [body] on every state change, on a thread of the SDK's own, until the returned
 * subscription's `unsubscribe()`.
 */
fun Observer.onStateChange(body: (ObserverState, ObserverReason?) -> Unit): ObserverSubscription =
    onStateChange(
        object : ObserverStateListener {
            override fun onStateChange(state: ObserverState, reason: ObserverReason?) = body(state, reason)
        },
    )

/**
 * Every frame until the writer closes the stream. Stopping the collection early (`first()`,
 * `take`, cancellation) cancels the stream, as `cancel()` does: the writer sees the reader leave.
 */
val StreamReader.frames: Flow<StreamFrame>
    get() {
        // Named, so `cancel()` below is the reader's, never a coroutine scope's.
        val reader = this
        return flow {
            var ended = false
            try {
                while (true) {
                    val frame = reader.next()
                    if (frame == null) {
                        ended = true
                        break
                    }
                    emit(frame)
                }
            } finally {
                if (!ended) withContext(NonCancellable) { reader.cancel() }
            }
        }
    }

/** The JSON a payload carries for one end of a stream. */
@Serializable
data class StreamRef(
    @SerialName("channel_id") val channelId: String,
    @SerialName("access_key") val accessKey: String,
    val direction: Direction,
) {
    @Serializable
    enum class Direction {
        /** An end to read: open it with [Worker.reader]. */
        @SerialName("read") READ,
        /** An end to write: open it with [Worker.writer]. */
        @SerialName("write") WRITE,
    }
}

/** The read end [ref] stands for. */
fun Worker.reader(ref: StreamRef): StreamReader = streamReader(jsonOrFail { III.json.encodeToString(ref) })

/** The write end [ref] stands for. */
fun Worker.writer(ref: StreamRef): StreamWriter = streamWriter(jsonOrFail { III.json.encodeToString(ref) })

/** This end's ref, to send in a payload or a result. */
fun StreamReader.ref(): StreamRef = jsonOrFail { III.json.decodeFromString(toJson()) }

/** This end's ref, to send in a payload. */
fun StreamWriter.ref(): StreamRef = jsonOrFail { III.json.decodeFromString(toJson()) }

@PublishedApi
internal class LambdaHandler(private val body: suspend (Invocation) -> String) : FunctionHandler {
    override suspend fun handle(invocation: Invocation): String =
        try {
            withContext(CurrentInvocation(invocation)) { body(invocation) }
        } catch (error: IiiException) {
            throw error
        } catch (error: CancellationException) {
            throw error
        } catch (error: VirtualMachineError) {
            throw error
        } catch (error: Throwable) {
            // `Error`s too (`TODO()`, a failed assertion): one that escaped would leave the
            // caller waiting until its timeout.
            throw IiiException.Other(error.toString())
        }
}
