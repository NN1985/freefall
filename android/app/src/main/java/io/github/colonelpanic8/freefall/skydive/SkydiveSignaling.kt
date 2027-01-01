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
    private val customInstructions: String = "",
    private val television: Boolean = false,
    private val tvToasts: Boolean = true,
    private val endpointUrl: String = "https://chatgpt.com/realtime/sd",
) : SkydiveSignaler {
    enum class Replies(
        val instruction: String,
    ) {
        NONE(SkydivePrompts.LIVE_SILENT),
        IN_APP(SkydivePrompts.LIVE_IN_APP),
        OVERLAY(SkydivePrompts.LIVE_OVERLAY),
        WATCH(SkydivePrompts.LIVE_WATCH),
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
            val currentTokens = access.current()
            val request =
                access
                    .authorize(Request.Builder().url(endpointUrl), currentTokens)
                    .header("User-Agent", USER_AGENT)
                    .header("Accept", "application/json")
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
                        throw SkydiveFailure(offerFailure(response, currentTokens.accessToken, currentTokens.accountId))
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
                    SkydivePrompts.context(
                        display = display,
                        replies = replies,
                        supportsPinch = supportsPinch,
                        virtualDisplay = virtualDisplay,
                        ttsReplies = ttsReplies,
                        notificationsSummary = notificationsSummary(),
                        customInstructions = customInstructions,
                        television = television,
                        hasInitialPrompt = goal.isNotBlank(),
                        tvToasts = tvToasts,
                    ),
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
        private const val MAX_ERROR_BODY_BYTES = 16 * 1024L
        private const val MAX_ERROR_SNIPPET = 200

        internal fun offerFailure(
            response: Response,
            accessToken: String,
            accountId: String?,
        ): String {
            val code = response.code
            if (response.header("cf-mitigated")?.equals("challenge", ignoreCase = true) == true) {
                return "Skydive HTTP $code: Cloudflare requested a browser challenge."
            }
            val detail = readBoundedErrorDetail(response, accessToken, accountId)
            if (detail != null) {
                return "Skydive HTTP $code: $detail" + if (code == 401) " Sign in to ChatGPT again." else ""
            }
            val reason =
                when (code) {
                    401 -> "Sign in to ChatGPT again."
                    403 -> "This ChatGPT account may not have Skydive access."
                    429 -> "The account has reached a Skydive usage limit."
                    else -> "The experimental service rejected the screen session."
                }
            return "Skydive HTTP $code. $reason"
        }

        private fun readBoundedErrorDetail(
            response: Response,
            accessToken: String,
            accountId: String?,
        ): String? {
            val raw =
                runCatching {
                    val source = response.body.source()
                    if (source.request(MAX_ERROR_BODY_BYTES + 1)) return null
                    source.buffer.readUtf8()
                }.getOrNull() ?: return null
            val parsed = runCatching { Json.parseToJsonElement(raw) as? JsonObject }.getOrNull() ?: return null
            val detailObj = parsed.obj("detail")
            val errorObj = parsed.obj("error")
            val message =
                parsed.str("detail")
                    ?: detailObj?.str("message")
                    ?: errorObj?.str("message")
                    ?: parsed.str("message")
                    ?: parsed.str("error")
            val errCode =
                detailObj?.str("code")
                    ?: errorObj?.str("code")
                    ?: parsed.str("code")
            val combined =
                when {
                    !message.isNullOrBlank() && !errCode.isNullOrBlank() && errCode !in message -> "$message ($errCode)"
                    !message.isNullOrBlank() -> message
                    !errCode.isNullOrBlank() -> errCode
                    else -> return null
                }
            val redacted =
                listOfNotNull(accessToken, accountId)
                    .filter { it.length >= 4 }
                    .fold(combined) { acc, secret -> acc.replace(secret, "<redacted>") }
            val cleaned =
                redacted
                    .replace(Regex("[\\p{Cc}\\p{Cf}]"), " ")
                    .replace(Regex("\\s+"), " ")
                    .trim()
            if (cleaned.isEmpty()) return null
            return if (cleaned.length > MAX_ERROR_SNIPPET) cleaned.take(MAX_ERROR_SNIPPET) + "..." else cleaned
        }
    }
}
