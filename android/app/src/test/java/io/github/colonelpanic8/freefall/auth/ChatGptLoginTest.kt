package io.github.colonelpanic8.freefall.auth

import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.TestCoroutineScheduler
import kotlinx.coroutines.test.runTest
import okhttp3.MediaType.Companion.toMediaType
import okhttp3.OkHttpClient
import okhttp3.Protocol
import okhttp3.Response
import okhttp3.ResponseBody.Companion.toResponseBody
import okio.Buffer
import okio.ByteString.Companion.encodeUtf8
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.IOException
import java.net.SocketTimeoutException

class ChatGptLoginTest {
    private val claims =
        """
        {"email":"freefall@example.test","exp":2000000000,
        "https://api.openai.com/auth":{"chatgpt_account_id":"acct-1","chatgpt_plan_type":"pro"}}
        """.trimIndent()
    private val token = "aGVhZGVy.${claims.encodeUtf8().base64Url()}.c2ln"
    private val sent = mutableMapOf<String, String>()
    private var pendingPolls = 2
    private var unreachablePolls = 0
    private var tokenPolls = 0

    private fun client(vararg overrides: Pair<String, Pair<Int, String>>) =
        OkHttpClient
            .Builder()
            .addInterceptor { chain ->
                val path = chain.request().url.encodedPath
                val buffer = Buffer().also { chain.request().body?.writeTo(it) }
                sent[path] = buffer.readUtf8()
                if (path == "/api/accounts/deviceauth/token") {
                    tokenPolls++
                    if (unreachablePolls > 0) {
                        unreachablePolls--
                        throw SocketTimeoutException("timeout")
                    }
                }
                val override = overrides.toMap()[path]
                val (code, body) =
                    override ?: when (path) {
                        "/api/accounts/deviceauth/usercode" -> {
                            200 to """{"device_auth_id":"dev-1","user_code":"BB4Z-SVECM","interval":"1"}"""
                        }

                        "/api/accounts/deviceauth/token" -> {
                            if (pendingPolls-- > 0) {
                                403 to """{"detail":"pending"}"""
                            } else {
                                200 to """{"authorization_code":"code-1","code_challenge":"chal","code_verifier":"ver"}"""
                            }
                        }

                        "/oauth/token" -> {
                            200 to """{"id_token":"$token","access_token":"$token","refresh_token":"refresh-2"}"""
                        }

                        else -> {
                            404 to "{}"
                        }
                    }
                Response
                    .Builder()
                    .request(chain.request())
                    .protocol(Protocol.HTTP_1_1)
                    .code(code)
                    .message("x")
                    .body(body.toResponseBody("application/json".toMediaType()))
                    .build()
            }.build()

    private fun login(
        client: OkHttpClient,
        scheduler: TestCoroutineScheduler,
    ) = ChatGptLogin(client, "https://auth.test", StandardTestDispatcher(scheduler))

    @Test
    fun `an approved code is exchanged for tokens that name the account`() =
        runTest {
            val login = login(client(), testScheduler)
            val code = login.requestCode()
            assertEquals("BB4Z-SVECM", code.userCode)
            assertEquals("https://auth.test/codex/device", code.verificationUrl)

            val tokens = login.awaitApproval(code)
            assertEquals("acct-1", tokens.accountId)
            assertEquals("pro", tokens.plan)
            assertEquals("freefall@example.test", tokens.email)
            assertEquals("refresh-2", tokens.refreshToken)
            assertEquals(2000000000L * 1000, tokens.expiresAt)
            val exchange = sent.getValue("/oauth/token")
            assertTrue(exchange.contains("grant_type=authorization_code"))
            assertTrue(exchange.contains("code_verifier=ver"))
            assertTrue(exchange.contains("redirect_uri=https%3A%2F%2Fauth.test%2Fdeviceauth%2Fcallback"))
        }

    @Test
    fun `a refresh that returns no new refresh token keeps the one already held`() =
        runTest {
            val login =
                login(
                    client("/oauth/token" to (200 to """{"id_token":"$token","access_token":"$token"}""")),
                    testScheduler,
                )
            val previous =
                ChatGptTokens(token, "stale", "refresh-1", "acct-1", "freefall@example.test", "pro", 0)
            val refreshed = login.refresh(previous)
            assertEquals("refresh-1", refreshed.refreshToken)
            assertEquals(token, refreshed.accessToken)
        }

    @Test
    fun `a poll that cannot reach the account keeps waiting for approval`() =
        runTest {
            unreachablePolls = 2
            pendingPolls = 1
            val login = login(client(), testScheduler)
            val code = login.requestCode()
            val tokens = login.awaitApproval(code)
            assertEquals("acct-1", tokens.accountId)
            assertEquals(4, tokenPolls)
        }

    @Test
    fun `a sign-in that never reaches the account reports the network failure`() =
        runTest {
            unreachablePolls = Int.MAX_VALUE
            val login = login(client(), testScheduler)
            val code = login.requestCode()
            val error = runCatching { login.awaitApproval(code) }.exceptionOrNull()
            assertTrue(error is IOException)
        }

    @Test
    fun `refresh falls back to access_token claims, expires_in, and previous metadata and treats 5xx as transient`() =
        runTest {
            val opaqueAccess = "opaque-access-token"
            val login =
                login(
                    client("/oauth/token" to (200 to """{"access_token":"$opaqueAccess","expires_in":3600}""")),
                    testScheduler,
                )
            val previous =
                ChatGptTokens("", "old", "refresh-1", "acct-prev", "prev@example.test", "plus", 1000L)
            val refreshed = login.refresh(previous)
            assertEquals(opaqueAccess, refreshed.accessToken)
            assertEquals("acct-prev", refreshed.accountId)
            assertEquals("prev@example.test", refreshed.email)
            assertEquals("plus", refreshed.plan)
            assertTrue(refreshed.expiresAt > System.currentTimeMillis())

            val outageLogin =
                login(
                    client("/oauth/token" to (503 to """{"error":{"message":"backend outage for refresh-1"}}""")),
                    testScheduler,
                )
            val err = runCatching { outageLogin.refresh(previous) }.exceptionOrNull()
            assertTrue(err is IOException)
            assertTrue(err!!.message.orEmpty().contains("<redacted>"))
            assertTrue(!err.message.orEmpty().contains("refresh-1"))
        }
}
