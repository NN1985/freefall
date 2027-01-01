package io.github.colonelpanic8.freefall.assistant

import io.github.colonelpanic8.freefall.SessionLifecycle
import io.github.colonelpanic8.freefall.SessionUiState
import org.junit.Assert.assertEquals
import org.junit.Test

class AssistantCueTrackerTest {
    private val starting = SessionUiState(lifecycle = SessionLifecycle.STARTING, assistantMode = true)
    private val running = starting.copy(lifecycle = SessionLifecycle.RUNNING)

    private fun cues(vararg states: SessionUiState): List<AssistantCue?> {
        val tracker = AssistantCueTracker()
        return states.map(tracker::next)
    }

    @Test
    fun `cues once when ready and once when the session ends despite reconnects`() {
        assertEquals(
            listOf(null, AssistantCue.START, null, null, AssistantCue.STOP, null),
            cues(starting, running, starting, running, SessionUiState(), SessionUiState()),
        )
    }

    @Test
    fun `stopping and failed startup both end with a stop cue`() {
        assertEquals(
            listOf(AssistantCue.START, AssistantCue.STOP, null),
            cues(running, running.copy(lifecycle = SessionLifecycle.STOPPING), SessionUiState()),
        )
        assertEquals(listOf(null, AssistantCue.STOP), cues(starting, SessionUiState(errorBanner = "failed")))
    }

    @Test
    fun `screen share sessions are silent`() {
        val share = running.copy(assistantMode = false)
        assertEquals(listOf(null, null, null), cues(share.copy(lifecycle = SessionLifecycle.STARTING), share, SessionUiState()))
    }

    @Test
    fun `watch sessions are silent on the phone`() {
        val watch = running.copy(fromWatch = true)
        assertEquals(listOf(null, null), cues(watch, SessionUiState(fromWatch = true)))
    }
}
