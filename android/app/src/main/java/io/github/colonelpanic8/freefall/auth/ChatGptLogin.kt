package io.github.colonelpanic8.freefall.auth

import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.withContext
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.put
import okhttp3.MediaType.Companion.toMediaType
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.RequestBody.Companion.toRequestBody
import okio.ByteString.Companion.decodeBase64
import java.io.IOException
import java.net.URLEncoder
import java.util.concurrent.TimeUnit

object ChatGpt {
    const val CLIENT_ID = "app_EMoamEEZ73f0CkXaXp7hrann"
    const val ISSUER = "https://auth.openai.com"
    const val ORIGINATOR = "freefall"
}

fun interface ChatGptTokenSource {
    suspend fun current(): ChatGptTokens
}

class SubscriptionAccess(
    private val tokens: ChatGptTokenSource,
) {
    suspend fun current(): ChatGptTokens = tokens.current()

    suspend fun authorize(builder: Request.Builder): Request.Builder = authorize(builder, tokens.current())

    fun authorize(
        builder: Request.Builder,
        current: ChatGptTokens,
    ): Request.Builder {
        builder.header("Authorization", "Bearer ${current.accessToken}")
        builder.header("originator", ChatGpt.ORIGINATOR)
        current.accountId?.takeIf { it.isNotBlank() }?.let { builder.header("chatgpt-account-id", it) }
        return builder
    }
}

data class ChatGptDeviceCode(
    val userCode: String,
    val verificationUrl: String,
    val deviceAuthId: String,
    val pollSeconds: Long,
)

data class ChatGptTokens(
    val idToken: String,
    val accessToken: String,
    val refreshToken: String,
    val accountId: String?,
    val email: String?,
    val plan: String?,
    val expiresAt: Long,
)

/**
 * Device-code login: asks for a one-time code, the user approves it in a browser,
 * and polls until OpenAI issues OAuth tokens.
 */
class ChatGptLogin(
    private val client: OkHttpClient = signInClient(),
    private val issuer: String = ChatGpt.ISSUER,
    private val ioDispatcher: CoroutineDispatcher = Dispatchers.IO,
) {
    private val json = Json { ignoreUnknownKeys = true }

    suspend fun requestCode(): ChatGptDeviceCode {
        val body = buildJsonObject { put("client_id", ChatGpt.CLIENT_ID) }
        val response =
            postJson("$issuer/api/accounts/deviceauth/usercode", body) { code, text ->
                check(code != 404) { "This account cannot sign in by device code." }
                error(authErrorMessage(code, text))
            }
        val interval = (response.str("interval")?.trim()?.toLongOrNull() ?: 5L).coerceIn(1L, 60L)
        return ChatGptDeviceCode(
            userCode = checkNotNull(response.str("user_code")?.takeIf { it.isNotBlank() }) { "The account returned no sign-in code." },
            verificationUrl = "$issuer/codex/device",
            deviceAuthId =
                checkNotNull(response.str("device_auth_id")?.takeIf { it.isNotBlank() }) { "The account returned no sign-in code." },
            pollSeconds = interval,
        )
    }

    suspend fun awaitApproval(code: ChatGptDeviceCode): ChatGptTokens {
        val attempts = (APPROVAL_WINDOW_SECONDS / code.pollSeconds).coerceAtLeast(1)
        val body =
            buildJsonObject {
                put("device_auth_id", code.deviceAuthId)
                put("user_code", code.userCode)
            }
        var reached = false
        var unreachable: IOException? = null
        repeat(attempts.toInt()) {
            var pending = false
            val granted =
                try {
                    postJson("$issuer/api/accounts/deviceauth/token", body) { status, text ->
                        if (status == 403 || status == 404) {
                            pending = true
                            JsonObject(emptyMap())
                        } else {
                            error(authErrorMessage(status, text))
                        }
                    }.also { reached = true }
                } catch (error: IOException) {
                    unreachable = error
                    pending = true
                    JsonObject(emptyMap())
                }
            if (!pending) return exchange(granted)
            delay(code.pollSeconds * 1000)
        }
        unreachable?.takeUnless { reached }?.let { throw it }
        error("That sign-in code expired before it was approved.")
    }

    private suspend fun exchange(granted: JsonObject): ChatGptTokens {
        val code =
            checkNotNull(granted.str("authorization_code")?.takeIf { it.isNotBlank() }) {
                "The account returned no authorization code."
            }
        val verifier =
            checkNotNull(granted.str("code_verifier")?.takeIf { it.isNotBlank() }) {
                "The account returned no PKCE verifier."
            }
        val form =
            listOf(
                "grant_type" to "authorization_code",
                "code" to code,
                "redirect_uri" to "$issuer/deviceauth/callback",
                "client_id" to ChatGpt.CLIENT_ID,
                "code_verifier" to verifier,
            ).joinToString("&") { (key, value) -> "$key=${URLEncoder.encode(value, "UTF-8")}" }
        val request =
            Request
                .Builder()
                .url("$issuer/oauth/token")
                .post(form.toRequestBody("application/x-www-form-urlencoded".toMediaType()))
                .build()
        return tokens(
            execute(request) { status, text ->
                error(authErrorMessage(status, text, secrets = listOf(code, verifier)))
            },
            previous = null,
        )
    }

    suspend fun refresh(previous: ChatGptTokens): ChatGptTokens {
        check(previous.refreshToken.isNotBlank()) { "That ChatGPT sign-in has expired. Sign in again." }
        val body =
            buildJsonObject {
                put("client_id", ChatGpt.CLIENT_ID)
                put("grant_type", "refresh_token")
                put("refresh_token", previous.refreshToken)
            }
        val response =
            postJson("$issuer/oauth/token", body) { code, text ->
                val message =
                    authErrorMessage(
                        code,
                        text,
                        secrets = listOf(previous.refreshToken, previous.accessToken, previous.idToken),
                    )
                if (code == 429 || code >= 500) throw IOException(message)
                error(message)
            }
        return tokens(response, previous)
    }

    private fun tokens(
        response: JsonObject,
        previous: ChatGptTokens?,
    ): ChatGptTokens {
        val idToken = response.str("id_token")?.takeIf { it.isNotBlank() } ?: previous?.idToken.orEmpty()
        val accessToken = response.str("access_token")?.takeIf { it.isNotBlank() } ?: previous?.accessToken
        check(accessToken != null) { "The account returned no usable tokens." }
        val idClaims = idToken.takeIf { it.isNotBlank() }?.let(::chatGptClaims)
        val accessClaims = chatGptClaims(accessToken)
        val expiresInMillis =
            (response["expires_in"] as? JsonPrimitive)
                ?.content
                ?.toLongOrNull()
                ?.takeIf { it > 0L }
                ?.times(1000L)
        val expiresAt =
            expiryOf(accessToken)
                ?: expiresInMillis?.let { System.currentTimeMillis() + it }
                ?: previous?.expiresAt
                ?: 0L
        return ChatGptTokens(
            idToken = idToken,
            accessToken = accessToken,
            refreshToken = response.str("refresh_token")?.takeIf { it.isNotBlank() } ?: previous?.refreshToken.orEmpty(),
            accountId = idClaims?.accountId ?: accessClaims.accountId ?: previous?.accountId,
            email = idClaims?.email ?: accessClaims.email ?: previous?.email,
            plan = idClaims?.plan ?: accessClaims.plan ?: previous?.plan,
            expiresAt = expiresAt,
        )
    }

    private suspend fun postJson(
        url: String,
        body: JsonObject,
        onFailure: (Int, String) -> JsonObject,
    ): JsonObject {
        val request =
            Request
                .Builder()
                .url(url)
                .post(body.toString().toRequestBody("application/json".toMediaType()))
                .build()
        return execute(request, onFailure)
    }

    private suspend fun execute(
        request: Request,
        onFailure: (Int, String) -> JsonObject,
    ): JsonObject =
        withContext(ioDispatcher) {
            client.newCall(request).awaitResponse { response ->
                val text = response.body.string()
                if (!response.isSuccessful) return@awaitResponse onFailure(response.code, text)
                runCatching { json.parseToJsonElement(text).jsonObject }
                    .getOrElse { error("The account returned an unreadable sign-in response.") }
            }
        }

    private companion object {
        const val APPROVAL_WINDOW_SECONDS = 15L * 60
    }
}

private fun signInClient(): OkHttpClient =
    OkHttpClient
        .Builder()
        .retryOnConnectionFailure(false)
        .followRedirects(false)
        .callTimeout(20, TimeUnit.SECONDS)
        .build()

internal class ChatGptClaims(
    val accountId: String?,
    val email: String?,
    val plan: String?,
)

internal fun chatGptClaims(idToken: String): ChatGptClaims {
    val claims = jwtClaims(idToken) ?: return ChatGptClaims(null, null, null)
    val auth = claims.obj("https://api.openai.com/auth")
    return ChatGptClaims(
        accountId = auth?.str("chatgpt_account_id"),
        email = claims.str("email") ?: claims.obj("https://api.openai.com/profile")?.str("email"),
        plan = auth?.str("chatgpt_plan_type"),
    )
}

internal fun expiryOf(jwt: String): Long? = (jwtClaims(jwt)?.get("exp") as? JsonPrimitive)?.content?.toLongOrNull()?.times(1000)

private fun jwtClaims(jwt: String): JsonObject? {
    val payload = jwt.split(".").getOrNull(1) ?: return null
    val decoded = payload.decodeBase64()?.utf8() ?: return null
    return runCatching { Json.parseToJsonElement(decoded).jsonObject }.getOrNull()
}

internal fun authErrorMessage(
    code: Int,
    body: String,
    secrets: List<String> = emptyList(),
): String {
    val parsed = runCatching { Json.parseToJsonElement(body).jsonObject }.getOrNull()
    val raw =
        parsed?.str("error_description")
            ?: parsed?.str("detail")
            ?: parsed?.obj("error")?.str("message")
            ?: parsed?.str("error")
            ?: body
    val sanitized = sanitizeAuthText(redactSecrets(raw, secrets)).take(200)
    return if (sanitized.isEmpty()) "ChatGPT sign-in failed ($code)." else "ChatGPT sign-in failed ($code): $sanitized"
}

private fun redactSecrets(
    text: String,
    secrets: List<String>,
): String {
    var result = text
    for (secret in secrets) {
        if (secret.length >= 4) result = result.replace(secret, "<redacted>")
    }
    return result
}

private fun sanitizeAuthText(text: String): String =
    text
        .replace(Regex("[\\p{Cc}\\p{Cf}]"), " ")
        .replace(Regex("\\s+"), " ")
        .trim()
