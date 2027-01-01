package io.github.colonelpanic8.freefall.tv

import io.github.colonelpanic8.freefall.control.PortalCommand
import io.github.colonelpanic8.freefall.control.PortalCommandFailure
import io.github.colonelpanic8.freefall.control.ScreenPoint
import io.github.colonelpanic8.freefall.control.ScreenPrimitives
import kotlinx.coroutines.delay
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test
import kotlin.math.abs

class LgTvControlTest {
    private val tv = FakeTv()
    private val client = tv.client()
    private val control = LgTvControl(client, toasts = { true })

    @After
    fun close() {
        client.close()
        tv.close()
    }

    @Test
    fun `pairing waits for the prompt and pins the certificate for later connections`() =
        runBlocking {
            val waiting = mutableListOf<Int>()
            val target = DiscoveredTv("uuid", "LG TV (localhost)", "localhost")
            val paired = tv.client(key = null).use { it.pair(target, waiting::add) }
            assertEquals("LG OLED77G5WUA", paired.name)
            assertEquals(FakeTv.KEY, paired.clientKey)

            tv.client(pin = paired.certSha256).use { it.connect() }

            FakeTv().use { impostor ->
                impostor.client(pin = paired.certSha256).use { other ->
                    val error = assertThrows(TvRejected::class.java) { runBlocking { other.connect() } }
                    assertTrue(error.message.orEmpty().contains("identity changed"))
                }
                assertEquals("the saved key must not reach another TV", 0, impostor.registrations.size)
            }
        }

    @Test
    fun `a revoked key asks to pair again instead of prompting on the TV`() {
        tv.accept = false
        val error = assertThrows(TvRejected::class.java) { runBlocking { tv.client(key = "revoked").use { it.connect() } } }
        assertTrue(error.message.orEmpty().contains("pair again"))
    }

    @Test
    fun `a TV in standby is reported as off`() {
        tv.standby = true
        // The hang-up can arrive before or after the registration is sent.
        repeat(30) {
            assertThrows(TvOff::class.java) { runBlocking { client.connect() } }
        }
    }

    @Test
    fun `text is never sent twice when the connection drops after sending`() {
        tv.answer = { _, socket ->
            socket.close(1001, null)
            "{}"
        }
        val error = assertThrows(TvConnectionLost::class.java) { command(ScreenPrimitives.inputCommand("hello", clear = false)) }
        assertTrue(error.sent)
        assertEquals(listOf("ssap://com.webos.service.ime/insertText"), tv.uris())
    }

    @Test
    fun `a screenshot survives a dropped connection`() =
        runBlocking {
            var drops = 0
            tv.answer = { _, socket ->
                if (drops++ == 0) socket.close(1001, null)
                "{}"
            }
            assertEquals("jpeg", String(control.screenshot()))
            assertEquals(2, tv.registrations.size)
        }

    @Test
    fun `refused typing reports a harmless failure and presses nothing else`() {
        tv.answer = { _, _ -> """{"returnValue":false,"errorText":"no input field"}""" }
        for (input in listOf(ScreenPrimitives.inputCommand("hello", clear = false), ScreenPrimitives.key(67))) {
            val error = assertThrows(PortalCommandFailure::class.java) { command(input) }
            assertFalse(error.dispatched)
            assertEquals("no input field", error.detail)
        }
        assertEquals(emptyList<String>(), tv.pointer)
    }

    @Test
    fun `text ending in a newline submits the field`() {
        command(ScreenPrimitives.inputCommand("cats\n", clear = false))
        assertEquals(listOf("insertText", "sendEnterKey"), tv.uris().map { it?.substringAfterLast('/') })
        assertEquals(
            """{"text":"cats","replace":false}""",
            tv.requests
                .first()
                .payload()
                .toString(),
        )
    }

    @Test
    fun `clicks land on their targets from the corner and from each other`() =
        runBlocking {
            for (target in listOf(ScreenPoint(960, 540), ScreenPoint(1900, 20), ScreenPoint(3, 1070))) {
                tv.pointer.clear()
                command(ScreenPrimitives.tap(target))
                awaitPointer { it.last() == "type:click\n\n" }
                pointerPosition = tv.pointer.fold(pointerPosition, ::simulate)
                assertTrue("$pointerPosition for $target", abs(pointerPosition.x - target.x) <= 3 && abs(pointerPosition.y - target.y) <= 3)
            }
        }

    @Test
    fun `a drag holds the button on the way and always lets go`() =
        runBlocking {
            command(ScreenPrimitives.swipe(ScreenPoint(300, 300), ScreenPoint(700, 300), 350))
            awaitPointer { "down:0" in it.last() && it.any { frame -> "down:1" in frame } }
            val held = tv.pointer.dropWhile { "down:1" !in it }
            assertTrue(held.dropLast(1).all { "down:1" in it })
        }

    @Test
    fun `the last reply appears once even when the session ends right after it`() =
        runBlocking {
            LgTvControl(tv.client(), toasts = { false }).run {
                toast("Hidden")
                close()
            }
            control.open()
            control.toast("Opened YouTube")
            control.toast("Opened YouTube")
            control.close()
            assertEquals(listOf("ssap://system.notifications/createToast"), tv.uris())
        }

    private var pointerPosition = ScreenPoint(1200, 700)

    private fun command(command: PortalCommand) = runBlocking { control.command(command) }

    private suspend fun awaitPointer(done: (List<String>) -> Boolean) =
        withTimeout(3_000) { while (tv.pointer.isEmpty() || !done(tv.pointer)) delay(5) }

    /** The acceleration measured on a real TV. */
    private fun simulate(
        at: ScreenPoint,
        frame: String,
    ): ScreenPoint {
        if (!frame.startsWith("type:move")) return at

        fun axis(name: String): Int {
            val delta = Regex("$name:(-?\\d+)").find(frame)!!.groupValues[1].toInt()
            return when (abs(delta)) {
                50 -> delta / 50 * 58
                5 -> delta / 5 * 11
                else -> delta * 2
            }
        }
        return ScreenPoint((at.x + axis("dx")).coerceIn(0, 1919), (at.y + axis("dy")).coerceIn(0, 1079))
    }
}
