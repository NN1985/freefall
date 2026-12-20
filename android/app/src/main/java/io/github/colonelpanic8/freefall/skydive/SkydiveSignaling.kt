package io.github.colonelpanic8.freefall.skydive

import io.github.colonelpanic8.freefall.BuildConfig
import io.github.colonelpanic8.freefall.auth.SubscriptionAccess
import io.github.colonelpanic8.freefall.auth.awaitResponse
import io.github.colonelpanic8.freefall.auth.obj
import io.github.colonelpanic8.freefall.auth.str
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.addJsonObject
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.put
import kotlinx.serialization.json.putJsonArray
import kotlinx.serialization.json.putJsonObject
import okhttp3.Call
import okhttp3.EventListener
import okhttp3.MediaType.Companion.toMediaType
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.RequestBody.Companion.toRequestBody
import okhttp3.Response
import java.io.IOException
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean

internal class OfferNotSent(
    cause: Throwable? = null,
) : IOException("The network changed before signaling.", cause)

/** Subscription-only SkydiveEvents/1 WebRTC signaling endpoint (`POST /realtime/sd`). */
class SkydiveSignaling(
    private val access: SubscriptionAccess,
    private val effort: String,
    client: OkHttpClient = OkHttpClient(),
    private val replies: Replies = Replies.OVERLAY,
    private val virtualDisplay: Boolean = false,
    private val ttsReplies: Boolean = false,
    private val notificationsSummary: () -> String? = { null },
    private val endpointUrl: String = "https://chatgpt.com/realtime/sd",
) : SkydiveSignaler {
    enum class Replies(
        val instruction: String,
    ) {
        NONE(SkydivePrompts.LIVE_SILENT),
        IN_APP(SkydivePrompts.LIVE_IN_APP),
        OVERLAY(SkydivePrompts.LIVE_OVERLAY),
    }

    private val http =
        client
            .newBuilder()
            .retryOnConnectionFailure(false)
            .followRedirects(false)
            .connectTimeout(5, TimeUnit.SECONDS)
            .callTimeout(25, TimeUnit.SECONDS)
            .readTimeout(25, TimeUnit.SECONDS)
            .build()

    override suspend fun answer(
        offer: String,
        goal: String,
        display: SkydiveDisplay,
        supportsPinch: Boolean,
    ): String = answerWhenReady(offer, goal, display, supportsPinch) {}

    internal suspend fun answerWhenReady(
        offer: String,
        goal: String,
        display: SkydiveDisplay,
        supportsPinch: Boolean,
        beforeSend: () -> Unit,
    ): String =
        withContext(Dispatchers.IO) {
            val request =
                access
                    .authorize(Request.Builder().url(endpointUrl))
                    .header("User-Agent", USER_AGENT)
                    .post(payload(offer, goal, display, supportsPinch).toString().toRequestBody("application/json".toMediaType()))
                    .build()
            val submitted = AtomicBoolean()
            val client =
                http
                    .newBuilder()
                    .eventListener(
                        object : EventListener() {
                            override fun requestHeadersStart(call: Call) {
                                submitted.set(true)
                            }
                        },
                    ).build()
            beforeSend()
            try {
                client.newCall(request).awaitResponse { response ->
                    if (!response.isSuccessful) {
                        val reason =
                            when (response.code) {
                                401 -> "Sign in to ChatGPT again."
                                403 -> "This ChatGPT account may not have Skydive access."
                                429 -> "The account has reached a Skydive usage limit."
                                else -> "The experimental service rejected the screen session."
                            }
                        throw SkydiveFailure("Skydive HTTP ${response.code}. $reason")
                    }
                    val answer =
                        Json
                            .parseToJsonElement(response.body.string())
                            .jsonObject
                            .obj("transport")
                            ?.str("sdp")
                    answer?.takeIf { it.isNotBlank() } ?: throw SkydiveFailure("Skydive returned no WebRTC answer.")
                }
            } catch (error: IOException) {
                if (!submitted.get()) throw OfferNotSent(error)
                throw SkydiveFailure("The connection dropped while starting Skydive. Try again.")
            }
        }

    internal fun payload(
        offer: String,
        goal: String,
        display: SkydiveDisplay,
        supportsPinch: Boolean = false,
    ): JsonObject =
        buildJsonObject {
            putJsonObject("session") {
                put("type", "skydive")
                putJsonObject("computer") {
                    put("platform", "macos")
                    put("reasoning_effort", effort)
                    putJsonArray("command_extensions") { add(JsonPrimitive("hangup")) }
                    if (replies != Replies.NONE) {
                        putJsonObject("drawing") {
                            putJsonArray("supported") {
                                add(JsonPrimitive("ink"))
                                add(JsonPrimitive("annotations.clear"))
                            }
                        }
                    }
                    putJsonObject("timing") {
                        put("sleep_mode", "relative")
                        put("client_monotonic", true)
                        put("client_action_freshness", true)
                    }
                }
                put(
                    "context",
                    SkydivePrompts.context(display, replies, supportsPinch, virtualDisplay, ttsReplies, notificationsSummary()),
                )
                if (goal.isNotBlank()) {
                    putJsonArray("input") {
                        addJsonObject {
                            put("type", "message")
                            put("role", "user")
                            putJsonArray("content") {
                                addJsonObject {
                                    put("type", "input_text")
                                    put("text", goal)
                                }
                            }
                        }
                    }
                }
            }
            putJsonObject("transport") {
                put("type", "webrtc")
                put("dcid", 0)
                put("sdp", offer)
            }
        }

    internal companion object {
        // No pinned `OAI-Client-Version`: the service rejects values below a moving minimum.
        const val USER_AGENT = "Freefall/${BuildConfig.VERSION_NAME} (android) SkydiveEvents/1"
    }
}
