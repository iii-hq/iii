// Test double for the Kotlin SDK. Exercise real serializers without a native library.
package dev.iii.sdk

import dev.iii.sdk.ffi.*
import kotlinx.serialization.Serializable
import kotlinx.serialization.json.*

object III {
    val json = Json { ignoreUnknownKeys = true; explicitNulls = false; encodeDefaults = true }
}

enum class Capture { INPUT }
@Serializable data class StreamRef(val fixture: Boolean)
val IiiException.code: String? get() = reason

suspend inline fun <reified I, reified O> Worker.call(functionId: String, input: I, namespace: String?): O {
    check(functionId == "clips::open" && namespace == "default")
    if (III.json.encodeToString(input) != """{"clip_id":"one"}""") throw IiiException("CLIP_MISSING")
    return III.json.decodeFromString<O>("""{"audio":{"fixture":true},"length":9}""")
}

fun Worker.observe(
    functionId: String, target: String, namespace: String?, args: JsonElement?, capture: List<Capture>?
): Observer {
    check(functionId == "clips::on-ready" && namespace == "default" && target == "app::accept")
    check(args.toString() == """{"folder":"inbox"}""" && capture == listOf(Capture.INPUT))
    return Observer()
}
