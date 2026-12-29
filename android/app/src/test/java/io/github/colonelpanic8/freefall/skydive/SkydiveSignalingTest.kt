package io.github.colonelpanic8.freefall.skydive

import io.github.colonelpanic8.freefall.auth.ChatGptTokenSource
import io.github.colonelpanic8.freefall.auth.ChatGptTokens
import io.github.colonelpanic8.freefall.auth.SubscriptionAccess
import io.github.colonelpanic8.freefall.auth.obj
import io.github.colonelpanic8.freefall.auth.str
import io.github.colonelpanic8.freefall.notifications.FreefallNotificationListener
import io.github.colonelpanic8.freefall.notifications.NotificationItem
import kotlinx.coroutines.test.runTest
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.jsonArray
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import okhttp3.OkHttpClient
import okhttp3.Protocol
import okhttp3.Response
import okhttp3.ResponseBody.Companion.toResponseBody
import okio.Buffer
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class SkydiveSignalingTest {
    @Test
    fun `listening starts with no invented user message and allows visible answers`() {
        val access = SubscriptionAccess { error("No network") }
        val signaling = SkydiveSignaling(access, "low", replies = SkydiveSignaling.Replies.OVERLAY)
        val session = signaling.payload("offer", "", SkydiveDisplay(640, 1152, 1080, 1920)).getValue("session").jsonObject
        assertFalse("input" in session)
        assertEquals(
            """["ink","annotations.clear"]""",
            session
                .obj("computer")
                ?.obj("drawing")
                ?.get("supported")
                .toString(),
        )
        assertTrue(session.str("context").orEmpty().contains("text1"))
    }

    @Test
    fun `in-app answers travel over ink without requiring an overlay`() {
        val access = SubscriptionAccess { error("No network") }
        val signaling = SkydiveSignaling(access, "low", replies = SkydiveSignaling.Replies.IN_APP)
        val session = signaling.payload("offer", "", SkydiveDisplay(640, 1152, 1080, 1920)).getValue("session").jsonObject
        assertTrue(
            session
                .obj("computer")
                ?.obj("drawing")
                ?.get("supported")
                .toString()
                .contains("\"ink\""),
        )
        assertTrue(session.str("context").orEmpty().contains(SkydivePrompts.LIVE_IN_APP))
        assertFalse(session.str("context").orEmpty().contains("@ff zoom in"))
        assertFalse(session.str("context").orEmpty().contains(SkydivePrompts.LIVE_VIRTUAL_DISPLAY))
    }

    @Test
    fun `virtual display sessions advertise the offscreen display prompt`() {
        val access = SubscriptionAccess { error("No network") }
        val signaling =
            SkydiveSignaling(
                access = access,
                effort = "low",
                replies = SkydiveSignaling.Replies.IN_APP,
                virtualDisplay = true,
            )
        val session =
            signaling.payload("offer", "", SkydiveDisplay(720, 1600, 720, 1600), supportsPinch = true).getValue("session").jsonObject
        val context = session.str("context").orEmpty()
        assertTrue(context.contains(SkydivePrompts.LIVE_VIRTUAL_DISPLAY))
        assertTrue(context.contains("@ff apps"))
        assertFalse(context.contains("Swipe up on the launcher"))
        assertTrue(context.contains(SkydivePrompts.LIVE_IN_APP.substringBefore("Use computer.text")))
        assertFalse(context.contains(SkydivePrompts.LIVE_TTS_REPLIES))
    }

    @Test
    fun `tts-enabled sessions advertise spoken reply hint`() {
        val access = SubscriptionAccess { error("No network") }
        val signaling =
            SkydiveSignaling(
                access = access,
                effort = "low",
                replies = SkydiveSignaling.Replies.IN_APP,
                virtualDisplay = true,
                ttsReplies = true,
            )
        val session =
            signaling.payload("offer", "", SkydiveDisplay(720, 1600, 720, 1600), supportsPinch = true).getValue("session").jsonObject
        val context = session.str("context").orEmpty()
        assertTrue(context.contains(SkydivePrompts.LIVE_VIRTUAL_DISPLAY))
        assertTrue(context.contains(SkydivePrompts.LIVE_TTS_REPLIES))
        assertFalse(context.contains("cannot hear you"))
    }

    @Test
    fun `notification summary omits ongoing items and is embedded in virtual display context`() {
        val now = 10_000_000L
        val summary =
            FreefallNotificationListener.formatPromptSummary(
                items =
                    listOf(
                        NotificationItem("k1", "com.msg", "Messages", "Mom", "Dinner at 7?", now - 120_000L, true, false, emptyList()),
                        NotificationItem("k2", "com.music", "Music", "Now Playing", "Track", now - 60_000L, false, true, emptyList()),
                    ),
                nowMillis = now,
            )
        assertTrue(summary.orEmpty().contains("Messages (2m ago): Mom — Dinner at 7?"))
        assertFalse(summary.orEmpty().contains("Now Playing"))

        val access = SubscriptionAccess { error("No network") }
        val signaling =
            SkydiveSignaling(
                access = access,
                effort = "low",
                replies = SkydiveSignaling.Replies.IN_APP,
                virtualDisplay = true,
                ttsReplies = true,
                notificationsSummary = { summary },
            )
        val session =
            signaling.payload("offer", "", SkydiveDisplay(720, 1600, 720, 1600), supportsPinch = true).getValue("session").jsonObject
        val context = session.str("context").orEmpty()
        assertTrue(context.contains("Dinner at 7?"))
        assertTrue(context.contains("@ff notifications"))
    }

    @Test
    fun `pinch-capable routes advertise @ff zoom commands without contradicting computer text`() {
        val access = SubscriptionAccess { error("No network") }
        val signaling = SkydiveSignaling(access, "low", replies = SkydiveSignaling.Replies.OVERLAY)
        val session =
            signaling.payload("offer", "", SkydiveDisplay(640, 1152, 1080, 1920), supportsPinch = true).getValue("session").jsonObject
        val context = session.str("context").orEmpty()
        assertTrue(context.contains("@ff zoom in"))
        assertTrue(context.contains("@ff zoom out"))
        assertTrue(context.contains("Use computer.text only for typing into an app or sending a @ff command."))
        assertFalse(context.contains("Use computer.text only for typing into an app."))
    }

    @Test
    fun `only the current goal and screen contract are signaled with fresh subscription credentials`() =
        runTest {
            var generation = 0
            val tokens = ChatGptTokenSource { ChatGptTokens("id", "access-${++generation}", "refresh", "account", null, null, 0) }
            val bodies = mutableListOf<String>()
            val client =
                OkHttpClient
                    .Builder()
                    .addInterceptor { chain ->
                        val request = chain.request()
                        assertEquals("https://chatgpt.com/realtime/sd", request.url.toString())
                        assertEquals("Bearer access-${bodies.size + 1}", request.header("Authorization"))
                        assertEquals("account", request.header("chatgpt-account-id"))
                        val userAgent = request.header("User-Agent").orEmpty()
                        assertTrue(userAgent.startsWith("Freefall/") && userAgent.endsWith(" (android) SkydiveEvents/1"))
                        assertNull(request.header("OAI-Client-Version"))
                        bodies += Buffer().also { request.body!!.writeTo(it) }.readUtf8()
                        val response =
                            Response
                                .Builder()
                                .request(request)
                                .protocol(Protocol.HTTP_1_1)
                                .message("answer")
                        if (bodies.size == 1) {
                            response.code(200).body("""{"transport":{"sdp":"answer"}}""".toResponseBody()).build()
                        } else {
                            response.code(403).body("secret in upstream error".toResponseBody()).build()
                        }
                    }.build()
            val signaling = SkydiveSignaling(SubscriptionAccess(tokens), "low", client)
            val display = SkydiveDisplay(640, 1152, 1080, 1920)
            assertEquals("answer", signaling.answer("offer", "Open Clock", display, supportsPinch = false))
            val problem = runCatching { signaling.answer("another", "Stop", display, supportsPinch = false) }.exceptionOrNull()
            assertTrue(problem is SkydiveFailure && problem.message.orEmpty().contains("403"))
            assertFalse(problem.toString().contains("secret"))
            assertEquals(2, bodies.size)
            val request = Json.parseToJsonElement(bodies.first()).jsonObject
            val session = request.getValue("session").jsonObject
            assertEquals(setOf("type", "computer", "context", "input"), session.keys)
            assertEquals("skydive", session.str("type"))
            assertTrue(session.str("context").orEmpty().contains("640 by 1152"))
            val message =
                session
                    .getValue("input")
                    .jsonArray
                    .single()
                    .jsonObject
            assertEquals("user", message.str("role"))
            assertEquals(
                "Open Clock",
                message
                    .getValue("content")
                    .jsonArray
                    .single()
                    .jsonObject
                    .str("text"),
            )
            assertEquals("low", session.obj("computer")?.str("reasoning_effort"))
            assertEquals("[\"hangup\"]", session.obj("computer")?.get("command_extensions").toString())
            assertEquals(
                "true",
                session
                    .obj("computer")
                    ?.obj("timing")
                    ?.get("client_action_freshness")
                    ?.jsonPrimitive
                    ?.content,
            )
            assertEquals("offer", request.obj("transport")?.str("sdp"))
            assertEquals("0", request.obj("transport")?.get("dcid").toString())
            assertFalse(bodies.last().contains("Open Clock"))
        }

    @Test
    fun `offer failures surface bounded redacted JSON details and Cloudflare challenges`() =
        runTest {
            val secretToken = "eyJhbGciOiJSUzI1NiJ9.supersecret"
            val tokens = ChatGptTokenSource { ChatGptTokens("id", secretToken, "refresh", "acct-secret", null, null, 0) }
            val cases =
                listOf(
                    Triple(403, """{"error":{"message":"Quota exceeded for $secretToken","code":"rate_limit_exceeded"}}""", null),
                    Triple(403, "<html>challenge</html>", "challenge"),
                    Triple(403, """{"detail":"private","padding":"${"x".repeat(16 * 1024)}"}""", null),
                )
            var idx = 0
            val client =
                OkHttpClient
                    .Builder()
                    .addInterceptor { chain ->
                        val (code, body, cf) = cases[idx++]
                        Response
                            .Builder()
                            .request(chain.request())
                            .protocol(Protocol.HTTP_1_1)
                            .code(code)
                            .message("fail")
                            .apply { if (cf != null) header("cf-mitigated", cf) }
                            .body(body.toResponseBody())
                            .build()
                    }.build()
            val signaling = SkydiveSignaling(SubscriptionAccess(tokens), "low", client)
            val display = SkydiveDisplay(640, 1152, 1080, 1920)

            val first = runCatching { signaling.answer("offer", "", display, false) }.exceptionOrNull()
            assertTrue(first is SkydiveFailure)
            assertTrue(first!!.message.orEmpty().contains("Quota exceeded for <redacted> (rate_limit_exceeded)"))
            assertFalse(first.message.orEmpty().contains(secretToken))

            val second = runCatching { signaling.answer("offer", "", display, false) }.exceptionOrNull()
            assertTrue(second!!.message.orEmpty().contains("Cloudflare requested a browser challenge"))

            val third = runCatching { signaling.answer("offer", "", display, false) }.exceptionOrNull()
            assertFalse(third!!.message.orEmpty().contains("private"))
            assertTrue(third.message.orEmpty().contains("may not have Skydive access"))
        }

    @Test
    fun `initial prompt omits wait-for-request guidance and tvToasts controls TV toast hint`() {
        val access = SubscriptionAccess { error("No network") }
        val display = SkydiveDisplay(960, 544, 1920, 1080)
        val withGoal =
            SkydiveSignaling(access, "low", television = true, tvToasts = false)
                .payload("offer", "Open YouTube", display)
                .getValue("session")
                .jsonObject
                .str("context")
                .orEmpty()
        assertFalse(withGoal.contains("Wait for a spoken or typed request"))
        assertFalse(withGoal.contains("appear briefly as a notification on the TV"))
    }
}
