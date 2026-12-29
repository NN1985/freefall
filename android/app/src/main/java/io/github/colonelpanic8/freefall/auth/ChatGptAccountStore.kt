package io.github.colonelpanic8.freefall.auth

import android.content.Context
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import kotlinx.serialization.json.put
import java.io.IOException

data class ChatGptAccount(
    val email: String?,
    val plan: String?,
) {
    val description: String
        get() =
            listOfNotNull(
                plan?.takeIf { it.isNotBlank() }?.let { "ChatGPT ${it.replaceFirstChar(Char::uppercase)}" } ?: "ChatGPT account",
                email?.takeIf { it.isNotBlank() },
            ).joinToString(" · ")
}

class ChatGptAccountStore(
    private val secrets: SecretStore,
    private val login: ChatGptLogin = ChatGptLogin(),
    private val now: () -> Long = System::currentTimeMillis,
    private val onChanged: () -> Unit = {},
) : ChatGptTokenSource {
    constructor(
        context: Context,
        login: ChatGptLogin = ChatGptLogin(),
        now: () -> Long = System::currentTimeMillis,
        onChanged: () -> Unit = {},
    ) : this(SecretStore(context), login, now, onChanged)

    private val mutex = Mutex()
    private val mutableAccount = MutableStateFlow(stored()?.account())

    val account: StateFlow<ChatGptAccount?> = mutableAccount.asStateFlow()

    val signedIn: Boolean get() = mutableAccount.value != null

    @Synchronized
    fun save(tokens: ChatGptTokens) {
        secrets.write(TOKENS, tokens.toJson().toString())
        mutableAccount.value = tokens.account()
        onChanged()
    }

    @Synchronized
    fun clear() {
        secrets.clear(TOKENS)
        mutableAccount.value = null
        onChanged()
    }

    override suspend fun current(): ChatGptTokens =
        mutex.withLock {
            val tokens = stored() ?: error("Sign in with ChatGPT to use Freefall.")
            if (tokens.expiresAt == 0L || tokens.expiresAt - now() > REFRESH_MARGIN_MILLIS) return@withLock tokens
            // Do not cancel an in-flight refresh once started so a rotated single-use refresh_token
            // is always persisted before returning or throwing.
            withContext(NonCancellable) {
                val refreshed =
                    try {
                        login.refresh(tokens)
                    } catch (error: CancellationException) {
                        throw error
                    } catch (error: IOException) {
                        throw error
                    } catch (_: Exception) {
                        error("That ChatGPT sign-in has expired. Sign in again.")
                    }
                synchronized(this@ChatGptAccountStore) {
                    check(stored() == tokens) { "The ChatGPT account changed during sign-in." }
                    save(refreshed)
                }
                refreshed
            }
        }

    private fun stored(): ChatGptTokens? {
        val raw = secrets.read(TOKENS) ?: return null
        return runCatching { Json.parseToJsonElement(raw).jsonObject.toTokens() }.getOrNull()
    }

    private companion object {
        const val TOKENS = "chatgpt.tokens"
        const val REFRESH_MARGIN_MILLIS = 2 * 60 * 1000L
    }
}

private fun ChatGptTokens.account() = ChatGptAccount(email, plan)

private fun ChatGptTokens.toJson(): JsonObject =
    buildJsonObject {
        put("id_token", idToken)
        put("access_token", accessToken)
        put("refresh_token", refreshToken)
        accountId?.let { put("account_id", it) }
        email?.let { put("email", it) }
        plan?.let { put("plan", it) }
        put("expires_at", expiresAt)
    }

private fun JsonObject.toTokens(): ChatGptTokens =
    ChatGptTokens(
        idToken = text("id_token").orEmpty(),
        accessToken = requireNotNull(text("access_token")),
        refreshToken = text("refresh_token").orEmpty(),
        accountId = text("account_id"),
        email = text("email"),
        plan = text("plan"),
        expiresAt = text("expires_at")?.toLongOrNull() ?: 0L,
    )

private fun JsonObject.text(key: String): String? = get(key)?.jsonPrimitive?.content
