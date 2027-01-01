package io.github.colonelpanic8.freefall.watch

import io.github.colonelpanic8.freefall.SessionLifecycle
import io.github.colonelpanic8.freefall.SessionUiState
import io.github.colonelpanic8.freefall.skydive.SessionPhase
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class WatchSessionsTest {
    private val running =
        SessionUiState(
            lifecycle = SessionLifecycle.RUNNING,
            virtualDisplay = true,
            fromWatch = true,
            phase = SessionPhase.LISTENING,
            statusLine = "Listening and watching",
            latestReply = "Timer set",
            repliedAt = 7L,
        )

    @Test
    fun `a running watch session offers its reply and screen`() {
        val session = running.toWatchSession()
        assertEquals(WatchSession.Phase.LISTENING, session.phase)
        assertEquals("Timer set" to 7L, session.reply to session.replyId)
        assertNull(session.status)
        assertTrue(session.hearsWatch && session.hasScreen)
        assertEquals(session, WatchLink.decode<WatchSession>(WatchLink.encode(session)))
    }

    @Test
    fun `sessions started on the phone keep its microphone and leave nothing behind`() {
        val session = running.copy(fromWatch = false)
        assertFalse(session.toWatchSession().hearsWatch)
        val ended = session.copy(lifecycle = SessionLifecycle.IDLE, errorBanner = "Old failure")
        assertEquals(WatchSession(), ended.toWatchSession())
        assertEquals("Unlock your phone", ended.toWatchSession("Unlock your phone").problem)
    }

    @Test
    fun `an ended watch session keeps its last reply and explains a failure`() {
        val session = running.copy(lifecycle = SessionLifecycle.IDLE, errorBanner = "Lost the connection").toWatchSession()
        assertFalse(session.active || session.hasScreen || session.hearsWatch)
        assertEquals("Timer set", session.reply)
        assertEquals("Lost the connection", session.problem)
    }

    @Test
    fun `messages from another version are ignored or tolerated`() {
        assertNull(WatchLink.decode<WatchCommand>("""{"action":"DANCE"}""".toByteArray()))
        assertNull(WatchLink.decode<WatchCommand>("not json".toByteArray()))
        assertEquals(WatchSession(), WatchLink.decode<WatchSession>("""{"future":true}""".toByteArray()))
    }
}
