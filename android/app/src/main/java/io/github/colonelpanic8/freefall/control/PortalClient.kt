package io.github.colonelpanic8.freefall.control

import kotlinx.coroutines.suspendCancellableCoroutine
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonElement
import kotlinx.serialization.json.JsonNull
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import okhttp3.Call
import okhttp3.Callback
import okhttp3.HttpUrl.Companion.toHttpUrl
import okhttp3.MediaType.Companion.toMediaType
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.RequestBody.Companion.toRequestBody
import okhttp3.Response
import java.io.IOException
import java.net.Proxy
import java.util.Base64
import java.util.concurrent.TimeUnit
import kotlin.coroutines.resumeWithException

interface ScreenTransport {
    suspend fun command(
        command: PortalCommand,
        canRetry: () -> Boolean = { true },
    ): Boolean

    suspend fun screenshot(): ByteArray
}

class PortalCommandFailure(
    val detail: String,
    val dispatched: Boolean = true,
    val recoverable: Boolean = false,
    val repaired: Boolean = false,
) : Exception("Screen control refused the command: $detail")

class CaptureRejected(
    val secure: Boolean,
) : Exception("Screen capture was rejected.")

/** Same-phone loopback HTTP client for Portal. */
class PortalClient(
    private val port: Int = 8080,
    private val token: () -> String,
    identity: PortalIdentity,
    client: OkHttpClient = OkHttpClient(),
) : ScreenTransport {
    init {
        require(port in 1..65535)
    }

    private val unreachable = "Portal is not responding on 127.0.0.1:$port."
    private val origin = "http://127.0.0.1:$port".toHttpUrl()
    private val http =
        client
            .newBuilder()
            .proxy(Proxy.NO_PROXY)
            .addNetworkInterceptor(identity)
            .retryOnConnectionFailure(false)
            .followRedirects(false)
            .followSslRedirects(false)
            .connectTimeout(2, TimeUnit.SECONDS)
            .readTimeout(10, TimeUnit.SECONDS)
            .callTimeout(12, TimeUnit.SECONDS)
            .build()

    /** Says why Portal cannot be used, or returns null when it is ready. */
    suspend fun problem(): String? {
        val credential = token().trim()
        val probe =
            http
                .newBuilder()
                .connectTimeout(HEALTH_TIMEOUT_MILLIS, TimeUnit.MILLISECONDS)
                .callTimeout(HEALTH_TIMEOUT_MILLIS * 2, TimeUnit.MILLISECONDS)
                .build()
        val call =
            probe.newCall(
                Request
                    .Builder()
                    .url(checkNotNull(origin.resolve("/version")))
                    .header("Authorization", "Bearer $credential")
                    .build(),
            )
        return suspendCancellableCoroutine { continuation ->
            continuation.invokeOnCancellation { call.cancel() }
            call.enqueue(
                object : Callback {
                    override fun onFailure(
                        call: Call,
                        e: IOException,
                    ) {
                        val problem = (e as? PortalIdentityException)?.message ?: unreachable
                        continuation.resumeWith(Result.success(problem))
                    }

                    override fun onResponse(
                        call: Call,
                        response: Response,
                    ) {
                        val problem =
                            response.use {
                                when {
                                    it.isSuccessful -> null
                                    it.code == 401 || it.code == 403 -> "Portal rejected the saved token."
                                    else -> unreachable
                                }
                            }
                        continuation.resumeWith(Result.success(problem))
                    }
                },
            )
        }
    }

    override suspend fun command(
        command: PortalCommand,
        canRetry: () -> Boolean,
    ): Boolean {
        require(command.method in ALLOWED_METHODS)
        result(request("/${command.method}", command.params))
        return true
    }

    override suspend fun screenshot(): ByteArray {
        val bytes = request("/screenshot?hideOverlay=true")
        val png =
            if (bytes.take(8).toByteArray().contentEquals(PNG_SIGNATURE)) {
                bytes
            } else {
                val encoded =
                    try {
                        result(bytes).jsonPrimitive.content
                    } catch (error: PortalCommandFailure) {
                        throw CaptureRejected("Secure window" in error.detail)
                    }
                Base64.getDecoder().decode(encoded)
            }
        require(png.size >= 24 && png.copyOfRange(0, 8).contentEquals(PNG_SIGNATURE)) { "Invalid PNG" }
        require(png.copyOfRange(12, 16).toString(Charsets.US_ASCII) == "IHDR") { "Missing PNG header" }
        return png
    }

    private fun result(bytes: ByteArray): JsonElement {
        val body = Json.parseToJsonElement(bytes.toString(Charsets.UTF_8)).jsonObject
        if (body["status"]?.jsonPrimitive?.content != "success") {
            throw PortalCommandFailure(body["error"]?.jsonPrimitive?.content.orEmpty())
        }
        return body["result"] ?: JsonNull
    }

    private suspend fun request(
        path: String,
        params: JsonObject? = null,
    ): ByteArray {
        val credential = token().trim()
        check(credential.isNotBlank()) { "Provision the Portal bearer token in Freefall settings." }
        val builder = Request.Builder().url(checkNotNull(origin.resolve(path))).header("Authorization", "Bearer $credential")
        if (params != null) builder.post(asciiJson(params).toRequestBody("application/json".toMediaType()))
        val call = http.newCall(builder.build())
        return suspendCancellableCoroutine { continuation ->
            continuation.invokeOnCancellation { call.cancel() }
            call.enqueue(
                object : Callback {
                    override fun onFailure(
                        call: Call,
                        e: IOException,
                    ) {
                        continuation.resumeWithException(
                            e as? PortalIdentityException
                                ?: IOException("Portal did not respond on port $port (${e.javaClass.simpleName})"),
                        )
                    }

                    override fun onResponse(
                        call: Call,
                        response: Response,
                    ) {
                        continuation.resumeWith(
                            runCatching {
                                response.use {
                                    check(it.isSuccessful) { "Portal HTTP ${it.code}" }
                                    val source = it.body.source()
                                    check(!source.request(MAX_RESPONSE_BYTES + 1)) { "Portal response exceeds the byte limit" }
                                    source.readByteArray()
                                }
                            },
                        )
                    }
                },
            )
        }
    }

    internal companion object {
        val ALLOWED_METHODS = setOf("tap", "swipe", "global", "keyboard/key", "keyboard/input")
        const val MAX_RESPONSE_BYTES = 24L * 1024 * 1024
        const val HEALTH_TIMEOUT_MILLIS = 750L
        val PNG_SIGNATURE = byteArrayOf(-119, 80, 78, 71, 13, 10, 26, 10)

        fun asciiJson(value: JsonObject) =
            buildString {
                value.toString().forEach { char ->
                    if (char.code > 127) append("\\u%04x".format(char.code)) else append(char)
                }
            }
    }
}
