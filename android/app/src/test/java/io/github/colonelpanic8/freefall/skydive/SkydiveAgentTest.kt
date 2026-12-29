@file:OptIn(kotlinx.coroutines.ExperimentalCoroutinesApi::class)

package io.github.colonelpanic8.freefall.skydive

import io.github.colonelpanic8.freefall.auth.str
import io.github.colonelpanic8.freefall.control.PortalCommand
import io.github.colonelpanic8.freefall.control.PortalCommandFailure
import io.github.colonelpanic8.freefall.control.ShizukuControlHost
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.async
import kotlinx.coroutines.awaitCancellation
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.test.advanceUntilIdle
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.jsonArray
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class SkydiveAgentTest {
    private val peer = FakePeer()
    private val agent = SkydiveAgent(peer, nanoTime = { peer.uptimeMillis * 1_000_000 })
    private val tap = ready("tap", """"type":"computer.click","button":"left"""")
    private val stop = ready("stop", """"type":"computer.stop"""")
    private val done = ready("done", """"type":"computer.hangup"""")

    @Test
    fun `post input frame needs both a newer sequence and a newer producer timestamp`() {
        assertTrue(FrameStamp(1, 50, 0, 0).fresh)
        assertFalse(FrameStamp(8, 120, 8, 100).fresh)
        assertFalse(FrameStamp(9, 90, 8, 100).fresh)
        assertFalse(FrameStamp(9, 100, 8, 100).fresh)
        assertTrue(FrameStamp(9, 101, 8, 100).fresh)
    }

    @Test
    fun `replayed IDs and older frames cannot issue a second tap`() =
        runTest {
            val move = ready("move", """"type":"computer.move","x":{"absolute":124},"y":{"relative":-200}""")
            peer.batch(move, tap)
            peer.batch(tap)
            peer.batch(ready("retry", """"type":"computer.click"""", 2_208_988_800_990L))
            peer.batch(done)
            val result = agent.run("Tap one button") {}
            assertEquals(SessionOutcome.COMPLETED, result.outcome)
            assertEquals(listOf("succeeded", "succeeded", "succeeded", "failed", "succeeded"), peer.statuses())
            assertEquals(
                """{"x":248,"y":600}""",
                peer.inputs
                    .single()
                    .params
                    .toString(),
            )
            assertEquals(1, agent.effects)
            assertEquals(1, peer.visuals.size)
            assertTrue(peer.closed)
        }

    @Test
    fun `text the screen refuses fails one command and leaves the session running`() =
        runTest {
            peer.execute = { if (peer.inputs.size == 1) throw SkydiveRejected("no text field is focused") }
            peer.batch(ready("type", """"type":"computer.text","text":"hello""""))
            peer.batch(tap)
            peer.batch(done)
            val result = agent.run("Type a search") {}
            assertEquals(SessionOutcome.COMPLETED, result.outcome)
            assertEquals(listOf("failed", "succeeded", "succeeded"), peer.statuses())
            assertEquals(1, agent.effects)
        }

    @Test
    fun `an Enter chosen before refused text was reported does not run`() =
        runTest {
            peer.execute = { if (peer.inputs.size == 1) throw SkydiveRejected("the text field lost focus") }
            val enter = """"type":"computer.press","key":"enter""""
            peer.batch(ready("type", """"type":"computer.text","text":"你好"""", 2_208_988_800_900L))
            peer.batch(ready("queued", enter, 2_208_988_800_900L))
            peer.batch(ready("later", enter, 2_208_988_801_100L))
            peer.batch(done)
            assertEquals(SessionOutcome.COMPLETED, agent.run("Send a message") {}.outcome)
            assertEquals(listOf("failed", "failed", "succeeded", "succeeded"), peer.statuses())
            assertEquals(listOf("keyboard/input", "keyboard/key"), peer.inputs.map { it.method })
        }

    @Test
    fun `only undelivered text refusals leave a phone session running`() {
        val refused = PortalCommandFailure("the text field lost focus", dispatched = false, recoverable = false)
        val broken = PortalCommandFailure("typing was not accepted", dispatched = false, recoverable = true)
        val partial = PortalCommandFailure("the text edit may have been applied", dispatched = true, recoverable = false)
        assertTrue(isHarmlessRefusal("keyboard/input", television = false, refused))
        assertFalse(isHarmlessRefusal("keyboard/input", television = false, broken))
        assertFalse(isHarmlessRefusal("keyboard/input", television = false, partial))
        assertFalse(isHarmlessRefusal("tap", television = false, refused))
        assertTrue(isHarmlessRefusal("tap", television = true, broken))
        assertFalse(isHarmlessRefusal("tap", television = true, partial))
    }

    @Test
    fun `separate taps without capture timestamps need a post-input frame`() =
        runTest {
            peer.execute = { peer.frameAfterInput = false }
            peer.batch(tap, ready("same-batch", """"type":"computer.click""""))
            peer.batch(ready("next-batch", """"type":"computer.click""""))
            val result = async { agent.run("Tap once") {} }
            runCurrent()
            assertEquals(1, peer.inputs.size)
            assertFalse(result.isCompleted)
            peer.frameAfterInput = true
            peer.batch(done)
            assertEquals(SessionOutcome.COMPLETED, result.await().outcome)
            assertEquals(listOf("succeeded", "failed", "failed", "succeeded"), peer.statuses())
        }

    @Test
    fun `follow-ups interrupt a wait and gate input until input accepted`() =
        runTest {
            peer.batch(ready("sleep", """"type":"computer.sleep","ms":50000"""))
            val result = async { agent.run("One task") {} }
            runCurrent()
            agent.sendFollowUp("Use the bottom option")
            runCurrent()
            val request = peer.sent.first { it["type"]?.jsonPrimitive?.content == "input.text.append" }
            assertEquals("Use the bottom option", request["text"]?.jsonPrimitive?.content)
            peer.event("""{"type":"input.accepted","client_event_id":"other"}""")
            peer.batch(ready("before", """"type":"computer.click""""))
            peer.event("""{"type":"input.accepted","client_event_id":${request["event_id"]}}""")
            peer.batch(tap)
            peer.batch(done)
            assertEquals(SessionOutcome.COMPLETED, result.await().outcome)
            assertEquals(listOf("failed", "failed", "succeeded", "succeeded"), peer.statuses())
        }

    @Test
    fun `the log explains commands without revealing typed text`() =
        runTest {
            val lines = mutableListOf<String>()
            val logged = SkydiveAgent(peer, log = { _, message -> lines += message })
            peer.execute = { if (peer.inputs.size == 2) throw SkydiveRejected("no text field is focused") }
            peer.batch(ready("first", """"type":"computer.text","text":"hunter2""""))
            peer.batch(ready("second", """"type":"computer.text","text":"hunter2""""))
            peer.batch(done)
            logged.run("Open the vault") {}
            assertTrue(lines.any { it.startsWith("text (7 characters) succeeded") })
            assertTrue("text (7 characters) did not run: no text field is focused" in lines)
            assertFalse(lines.any { "hunter2" in it || "vault" in it })
        }

    @Test
    fun `stop reports one finished turn and waits for an explicit follow-up on the same peer`() =
        runTest {
            val updates = mutableListOf<SessionProgress>()
            peer.batch(ready("reply", """"type":"computer.ink","tool":"text1","text":"Half time","points":["40,90"]"""))
            peer.batch(ready("hold", """"type":"computer.hold","key":"shift""""), stop)
            peer.batch(stop)
            peer.batch(ready("idle", """"type":"computer.sleep","ms":250"""))
            val result = async { agent.run("Watch the match") { updates += it } }
            advanceUntilIdle()

            assertFalse(result.isCompleted)
            assertTrue(peer.stopReasons.isEmpty())
            assertEquals(1, updates.count { it.phase == SessionPhase.TURN_ENDED })
            assertEquals(SessionPhase.TURN_ENDED, updates.last().phase)
            assertEquals("Half time", updates.last().latestReply)
            assertTrue(updates.last().statusLine.contains("follow-up"))
            assertTrue(peer.sent.all { it.str("type") == "computer.command.results" })
            val held = peer.sent[1].getValue("held_modifiers").jsonArray
            assertTrue(held.isEmpty())
            assertEquals(List(5) { "succeeded" }, peer.statuses())

            agent.sendFollowUp("Continue")
            runCurrent()
            assertEquals(SessionPhase.THINKING, updates.last().phase)
            val request = peer.sent.single { it.str("type") == "input.text.append" }
            peer.event("""{"type":"input.accepted","client_event_id":${request["event_id"]}}""")
            peer.batch(tap)
            runCurrent()
            assertEquals(SessionPhase.LISTENING, updates.last().phase)
            assertEquals(1, peer.inputs.size)
            assertEquals(0, peer.reconnections)
            peer.batch(done)
            val ended = result.await()
            assertEquals(SessionOutcome.COMPLETED, ended.outcome)
            assertEquals(listOf(ended.summary), peer.stopReasons)
            assertEquals(listOf(false), peer.stopErrors)
        }

    @Test
    fun `a paused screen blocks input but does not hide a turn ending or a hangup`() =
        runTest {
            peer.visibleSinceMillis = null
            peer.pausedByUser = true
            val updates = mutableListOf<SessionProgress>()
            peer.batch(tap, stop)
            peer.batch(done)
            val result = agent.run("Tap") { updates += it }
            assertEquals(SessionOutcome.COMPLETED, result.outcome)
            assertTrue(peer.inputs.isEmpty())
            assertEquals(listOf("failed", "succeeded", "succeeded"), peer.statuses())
            assertEquals(SessionPhase.TURN_ENDED, updates.last().phase)
        }

    @Test
    fun `connection loss ends the session and shows one actionable notice`() =
        runTest {
            peer.batch(tap)
            peer.events.close(SkydiveDisconnected())
            val result = agent.run("Tap") {}
            assertEquals(SessionOutcome.FAILED, result.outcome)
            assertTrue(result.summary.contains("new session"))
            assertTrue(result.summary.contains("Earlier inputs"))
            assertEquals(listOf(result.summary), peer.stopReasons)
            assertEquals(listOf(true), peer.stopErrors)
            assertTrue(peer.closed)
        }

    @Test
    fun `server timeouts and limits are distinguished from a clean close`() =
        runTest {
            val reasons =
                listOf("idle_timeout", "session_timeout", "action_limit", "rate_limit_exceeded", "error", "server_error", "hangup")
            for (reason in reasons) {
                val remote = FakePeer()
                remote.event("""{"type":"session.closed","reason":"$reason"}""")
                val ended = SkydiveAgent(remote).run("Watch the match") {}
                val failure = reason != "hangup"
                assertEquals(reason, if (failure) SessionOutcome.FAILED else SessionOutcome.COMPLETED, ended.outcome)
                assertTrue(reason, ended.summary.contains(if (reason == "idle_timeout") "idle" else reason))
                assertEquals(reason, listOf(ended.summary), remote.stopReasons)
                assertEquals(reason, listOf(failure), remote.stopErrors)
            }
        }

    @Test
    fun `session notices omit untrusted free form close reasons`() =
        runTest {
            peer.event("""{"type":"session.closed","reason":"sensitive text from screen"}""")
            val result = agent.run("Watch the match") {}
            assertFalse(result.summary.contains("sensitive"))
            assertEquals(listOf(result.summary), peer.stopReasons)
        }

    @Test
    fun `a failed final acknowledgment preserves the reason screen control stopped`() =
        runTest {
            peer.execute = { throw SkydiveFailure(ShizukuControlHost.SERVER_STOPPED) }
            peer.canSend = false
            peer.batch(tap)
            val result = agent.run("Tap") {}
            assertEquals(SessionOutcome.FAILED, result.outcome)
            assertEquals(ShizukuControlHost.SERVER_STOPPED, result.summary)
            assertEquals(listOf(result.summary), peer.stopReasons)
        }

    @Test
    fun `a service error ends the session only while a message is unconfirmed`() =
        runTest {
            val error = """{"type":"error","error":{"code":"invalid_event"}}"""
            val updates = mutableListOf<SessionProgress>()
            peer.event(error)
            val result = async { agent.run("One task") { updates += it } }
            runCurrent()
            assertEquals(SessionPhase.SERVICE_ERROR, updates.last().phase)
            assertTrue(updates.last().statusLine.contains("invalid_event"))
            assertTrue(peer.stopReasons.isEmpty())
            peer.batch(tap)
            runCurrent()
            assertEquals(SessionPhase.LISTENING, updates.last().phase)
            assertEquals(listOf("succeeded"), peer.statuses())
            assertFalse(result.isCompleted)
            agent.sendFollowUp("Use the bottom option")
            runCurrent()
            peer.event(error)
            assertEquals(SessionOutcome.FAILED, result.await().outcome)
            assertTrue(result.await().summary.contains("invalid_event"))
            assertEquals(listOf(result.await().summary), peer.stopReasons)
        }

    @Test
    fun `stop waits for accepted input and skips subsequent inputs`() =
        runTest {
            val writing = CompletableDeferred<Unit>()
            peer.execute = { writing.await() }
            peer.batch(tap, ready("next", """"type":"computer.click""""))
            val result = async { agent.run("Two taps") {} }
            runCurrent()
            assertEquals(1, peer.inputs.size)
            agent.cancel()
            runCurrent()
            assertFalse(peer.closed)
            writing.complete(Unit)
            val ended = result.await()
            assertEquals(SessionOutcome.COMPLETED, ended.outcome)
            assertTrue(peer.closed)
            assertTrue(peer.stopReasons.isEmpty())
            assertEquals(1, agent.effects)
            assertEquals(1, peer.inputs.size)
        }

    @Test
    fun `safety block stops session and displays stop reason`() =
        runTest {
            peer.event("""{"type":"computer.safety.started"}""")
            peer.batch(tap)
            peer.event("""{"type":"computer.safety.finished","outcome":"blocked","explanation":"private"}""")
            peer.batch(done)
            val result = agent.run("Tap") {}
            assertEquals(SessionOutcome.FAILED, result.outcome)
            assertTrue(peer.closed)
            assertEquals(listOf("Freefall stopped. OpenAI blocked an action."), peer.stopReasons)
            assertEquals(emptyList<PortalCommand>(), peer.inputs)
        }

    @Test
    fun `reply labels update both in-app state and overlay reply peek`() =
        runTest {
            peer.batch(ready("reply", """"type":"computer.ink","tool":"text1","text":"Tap the gear icon","points":["40,90"]"""))
            peer.batch(done)
            val replies = mutableListOf<String>()
            val result = agent.run("Where are settings?") { it.latestReply?.let(replies::add) }
            assertEquals(SessionOutcome.COMPLETED, result.outcome)
            assertEquals("Tap the gear icon", replies.last())
            assertEquals(listOf("Tap the gear icon"), peer.replies)
            assertEquals("Tap the gear icon", (peer.drawn.single() as SkydiveInk.Mark).label)
        }

    @Test
    fun `local @ff zoom executes pinch, requires fresh frame, and rejects malformed @ff without typing`() =
        runTest {
            peer.supportsPinch = true
            peer.execute = { peer.frameAfterInput = false }
            peer.batch(
                ready("z1", """"type":"computer.text","text":"@ff zoom in 250,500""""),
                ready("z2", """"type":"computer.text","text":"@ff zoom in""""),
            )
            peer.batch(ready("z3", """"type":"computer.text","text":"@ff zoom out""""))
            val result = async { agent.run("Zoom in on the map") {} }
            runCurrent()
            assertEquals(1, peer.inputs.size)
            assertEquals("pinch", peer.inputs.single().method)
            assertTrue(peer.visuals.single() is InputVisual.Pinch)
            peer.frameAfterInput = true
            peer.batch(ready("bad", """"type":"computer.text","text":"@ff bogus""""))
            peer.batch(done)
            val ended = result.await()
            assertEquals(SessionOutcome.COMPLETED, ended.outcome)
            assertEquals(listOf("succeeded", "failed", "failed", "failed", "succeeded"), peer.statuses())
            assertEquals(1, peer.inputs.size)
            assertEquals("pinch", ended.steps.first().kind)
        }

    @Test
    fun `interrupt abandons pending inputs and queued batches and reopens on a fresh connection`() =
        runTest {
            peer.batch(
                ready("sleep", """"type":"computer.sleep","ms":50000"""),
                ready("skipped", """"type":"computer.click""""),
            )
            val result = async { agent.run("Wait then tap") {} }
            runCurrent()
            val old = peer.events
            peer.batch(tap)
            peer.batch(done)
            agent.sendFollowUp("Stale follow-up")
            agent.interruptCurrentWork()
            agent.sendFollowUp("Fresh request")
            runCurrent()
            assertFalse(result.isCompleted)
            assertEquals(1, peer.reconnections)
            assertTrue(peer.events !== old)
            assertTrue(peer.inputs.isEmpty())
            val followUp = peer.sent.single { it.str("type") == "input.text.append" }
            assertEquals("Fresh request", followUp.str("text"))
            peer.batch(ready("tooEarly", """"type":"computer.click""""))
            peer.event("""{"type":"input.accepted","client_event_id":${followUp["event_id"]}}""")
            peer.batch(tap)
            peer.batch(done)
            assertEquals(SessionOutcome.COMPLETED, result.await().outcome)
            assertEquals(listOf("failed", "succeeded", "succeeded"), peer.statuses())
            assertEquals(1, peer.inputs.size)
        }

    @Test
    fun `interrupt while previewing an input prevents dispatch and drops late acknowledgments`() =
        runTest {
            val updates = mutableListOf<SessionProgress>()
            peer.onShowInput = { awaitCancellation() }
            peer.event("""{"type":"computer.label.updated","text":"Previous task"}""")
            peer.batch(tap)
            val result = async { agent.run("Tap") { updates += it } }
            runCurrent()
            assertEquals(1, peer.visuals.size)
            val old = peer.events
            agent.interruptCurrentWork()
            runCurrent()
            old.trySend("""{"type":"input.accepted","client_event_id":"late"}""")
            old.trySend("""{"type":"computer.label.updated","text":"Stale reply"}""")
            runCurrent()
            assertEquals(SessionPhase.NEW_CONVERSATION, updates.last().phase)
            assertTrue(updates.last().statusLine.contains("Repeat"))
            assertNull(updates.last().latestReply)
            assertTrue(peer.sent.isEmpty())
            assertTrue(peer.inputs.isEmpty())
            assertEquals(listOf("Previous task"), peer.replies)
            peer.batch(done)
            assertEquals(SessionOutcome.COMPLETED, result.await().outcome)
        }

    @Test
    fun `interrupt discards held modifiers even for a command already dispatched`() =
        runTest {
            val accepted = CompletableDeferred<Unit>()
            peer.execute = { accepted.await() }
            peer.batch(tap, ready("queued", """"type":"computer.text","text":"old""""))
            val result = async { agent.run("Type") {} }
            runCurrent()
            agent.interruptCurrentWork()
            runCurrent()
            assertEquals(0, peer.reconnections)
            accepted.complete(Unit)
            runCurrent()
            assertEquals(1, peer.inputs.size)
            assertEquals(1, peer.reconnections)
            peer.batch(ready("hold", """"type":"computer.hold","key":"shift""""))
            runCurrent()
            assertEquals(
                1,
                peer.sent
                    .last()["held_modifiers"]
                    ?.jsonArray
                    ?.size,
            )
            agent.interruptCurrentWork()
            runCurrent()
            peer.batch(ready("new", """"type":"computer.text","text":"fresh""""))
            peer.batch(done)
            assertEquals(SessionOutcome.COMPLETED, result.await().outcome)
            assertTrue(
                peer.sent
                    .last()
                    .getValue("held_modifiers")
                    .jsonArray
                    .isEmpty(),
            )
            assertEquals(2, peer.inputs.size)
        }

    @Test
    fun `pre-dispatch Shizuku failure stops session with exact reason and stop notice`() =
        runTest {
            peer.execute = { throw SkydiveFailure(ShizukuControlHost.SERVER_STOPPED, inputUncertain = false) }
            peer.batch(tap)
            val result = agent.run("Tap once") {}
            assertEquals(SessionOutcome.FAILED, result.outcome)
            assertEquals(ShizukuControlHost.SERVER_STOPPED, result.summary)
            assertEquals(listOf(ShizukuControlHost.SERVER_STOPPED), peer.stopReasons)
            assertEquals("not_dispatched", result.steps.single().status)
        }

    @Test
    fun `uncertain Shizuku failure preserves diagnosis instead of generic unknown text`() =
        runTest {
            peer.execute = {
                throw SkydiveFailure(ShizukuControlHost.HELPER_STOPPED_DURING_INPUT, inputUncertain = true)
            }
            peer.batch(tap)
            val result = agent.run("Tap once") {}
            assertEquals(SessionOutcome.UNKNOWN, result.outcome)
            assertEquals(ShizukuControlHost.HELPER_STOPPED_DURING_INPUT, result.summary)
            assertEquals(listOf(ShizukuControlHost.HELPER_STOPPED_DURING_INPUT), peer.stopReasons)
            assertEquals("outcome_unknown", result.steps.single().status)
        }

    @Test
    fun `stream failure after connecting displays stop notice with exact reason`() =
        runTest {
            peer.onStream = { throw SkydiveFailure(ShizukuControlHost.SERVER_STOPPED) }
            val result = agent.run("Watch screen") {}
            assertEquals(SessionOutcome.FAILED, result.outcome)
            assertEquals(ShizukuControlHost.SERVER_STOPPED, result.summary)
            assertEquals(listOf(ShizukuControlHost.SERVER_STOPPED), peer.stopReasons)
        }

    @Test
    fun `screen control failure messages distinguish repaired, partial, and semantic failures`() {
        val repaired =
            formatScreenControlFailure(
                "shizuku",
                PortalCommandFailure("touch was not accepted", dispatched = false, recoverable = true, repaired = true),
            )
        assertTrue(repaired.contains("even after restarting Freefall's Shizuku helper"))
        assertTrue(repaired.contains("Open Shizuku and restart it"))

        val partial =
            formatScreenControlFailure(
                "shizuku",
                PortalCommandFailure("the gesture was only partly delivered", dispatched = true, recoverable = true, repaired = false),
            )
        assertTrue(partial.contains("Check the screen"))
        assertTrue(partial.contains("restart Shizuku"))

        val semantic =
            formatScreenControlFailure(
                "shizuku",
                PortalCommandFailure("no text field is focused", dispatched = false, recoverable = false, repaired = false),
            )
        assertFalse(semantic.contains("Shizuku"))
        assertTrue(semantic.contains("no text field is focused"))

        val portalDefault = formatScreenControlFailure("portal", PortalCommandFailure("accessibility timeout"))
        assertTrue(portalDefault.contains("accessibility timeout"))
        assertTrue(portalDefault.contains("Check the screen"))
    }

    @Test
    fun `a resize drops commands for the old screen and maps new ones to the new screen`() =
        runTest {
            val at = { x: Int, y: Int -> """"type":"computer.click","x":$x,"y":$y""" }
            peer.batch(ready("hold", """"type":"computer.hold","key":"left""""))
            val result = async { agent.run("Open the game") {} }
            runCurrent()
            peer.uptimeMillis = 5_000
            peer.visibleSinceMillis = null
            peer.batch(ready("during", at(100, 100)))
            runCurrent()
            peer.display = SkydiveDisplay(1000, 500, 2000, 1000)
            peer.visibleSinceMillis = 5_000
            peer.batch(ready("old", at(100, 100), NTP + 4_900))
            peer.batch(ready("untimed", at(100, 100)))
            runCurrent()
            assertTrue(peer.inputs.isEmpty())
            peer.uptimeMillis = 6_000
            peer.batch(ready("release", """"type":"computer.release"""", NTP + 5_900))
            peer.batch(ready("blind", """"type":"computer.click"""", NTP + 5_900))
            peer.batch(ready("new", at(900, 400), NTP + 5_900))
            peer.batch(done)
            assertEquals(SessionOutcome.COMPLETED, result.await().outcome)
            assertEquals(
                listOf("succeeded", "failed", "failed", "failed", "succeeded", "failed", "succeeded", "succeeded"),
                peer.statuses(),
            )
            assertEquals(List(4) { "screen_changed_look_again" }, peer.codes())
            assertEquals(
                """{"x":1800,"y":800}""",
                peer.inputs
                    .single()
                    .params
                    .toString(),
            )
        }

    @Test
    fun `a resize while an input is being previewed prevents dispatch`() =
        runTest {
            peer.onShowInput = { peer.visibleSinceMillis = 100 }
            peer.batch(tap)
            peer.batch(done)
            assertEquals(SessionOutcome.COMPLETED, agent.run("Tap") {}.outcome)
            assertTrue(peer.inputs.isEmpty())
            assertEquals(listOf("screen_changed_look_again"), peer.codes())
        }

    @Test
    fun `refused actions tell Skydive and the user why`() =
        runTest {
            val updates = mutableListOf<SessionProgress>()
            peer.pausedByUser = true
            peer.visibleSinceMillis = null
            peer.batch(tap, ready("next", """"type":"computer.click""""))
            peer.batch(ready("again", """"type":"computer.click""""))
            val result = async { agent.run("Tap") { updates += it } }
            runCurrent()
            assertEquals(listOf("screen_control_paused", "screen_control_paused", "screen_control_paused"), peer.codes())
            val step = updates.last().steps.single()
            assertEquals("refused", step.status)
            assertEquals("Skipped click: Freefall is open, so screen control is paused", step.detail)
            agent.cancel()
            assertEquals(mapOf("screen_control_paused" to 2), result.await().refusals)
        }

    @Test
    fun `capture times stay comparable after the phone sleeps`() {
        var wall = 1_000_000L
        var uptime = 10_000L
        val clock = MediaClock({ wall }, { uptime })
        val webRtcOffset = clock.anchor()
        uptime += 5_000
        wall += 5_000 + 3_600_000
        clock.anchor()
        assertEquals(uptime, clock.uptimeMillis(webRtcOffset + uptime))
    }

    private fun ready(
        id: String,
        command: String,
        capture: Long = 0,
    ) = """{"op":"ready","command_id":"$id","input_video_capture_ntp_ms":$capture,"command":{$command}}"""

    private class FakePeer : SkydiveSession {
        override val backend = "fixture"
        override var display = SkydiveDisplay(500, 1000, 1000, 2000)
        var uptimeMillis = 1_000L

        override fun captureMillis(ntpMillis: Long) = ntpMillis - NTP

        override var supportsPinch = false
        override var streamProblem: String? = null
        override var visibleSinceMillis: Long? = 0L
        override var frameAfterInput = true
        override var pausedByUser = false
        override var events = Channel<String>(Channel.UNLIMITED)
        var reconnections = 0
        var onShowInput: suspend () -> Unit = {}
        var onStream: suspend () -> Nothing = { awaitCancellation() }

        override fun interrupt() = Unit

        override suspend fun reconnect(): SkydiveDisplay {
            reconnections++
            events = Channel(Channel.UNLIMITED)
            return connect("")
        }

        val sent = mutableListOf<JsonObject>()
        val inputs = mutableListOf<PortalCommand>()
        val visuals = mutableListOf<InputVisual>()
        var closed = false
        var execute: suspend () -> Unit = {}
        val drawn = mutableListOf<SkydiveInk>()
        val labels = mutableListOf<String?>()
        val replies = mutableListOf<String?>()
        val stopReasons = mutableListOf<String>()
        val stopErrors = mutableListOf<Boolean>()

        override suspend fun showStopReason(
            reason: String,
            isError: Boolean,
        ) {
            stopReasons += reason
            stopErrors += isError
        }

        override suspend fun showLabel(text: String?) {
            labels += text
        }

        override suspend fun showReply(text: String?) {
            replies += text
        }

        override suspend fun showInput(visual: InputVisual) {
            visuals += visual
            onShowInput()
        }

        override suspend fun draw(ink: SkydiveInk): String? {
            drawn += ink
            return null
        }

        fun event(json: String) = events.trySend(json).getOrThrow()

        fun batch(vararg updates: String) = event("""{"type":"computer.commands","updates":[${updates.joinToString()}]}""")

        fun statuses() =
            sent.flatMap { it["results"]?.jsonArray.orEmpty() }.map {
                it.jsonObject
                    .getValue("status")
                    .jsonPrimitive.content
            }

        fun codes() = sent.flatMap { it["results"]?.jsonArray.orEmpty() }.mapNotNull { it.jsonObject.str("code") }

        override suspend fun connect(goal: String) = display

        override suspend fun stream(): Nothing = onStream()

        var canSend = true

        override fun send(event: String) = canSend && sent.add(Json.parseToJsonElement(event).jsonObject)

        override fun moveCursor(
            x: Int,
            y: Int,
        ) = Unit

        override suspend fun perform(
            command: PortalCommand,
            current: () -> Boolean,
        ): Boolean {
            if (!current()) return false
            inputs += command
            execute()
            return true
        }

        override suspend fun close() {
            closed = true
        }
    }

    private companion object {
        const val NTP = 2_208_988_800_000L
    }
}
