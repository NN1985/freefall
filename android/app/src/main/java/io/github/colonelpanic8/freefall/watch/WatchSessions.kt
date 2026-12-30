package io.github.colonelpanic8.freefall.watch

import io.github.colonelpanic8.freefall.SessionUiState
import io.github.colonelpanic8.freefall.skydive.SessionPhase

/** [setup] explains why the watch's last request could not start a session. */
internal fun SessionUiState.toWatchSession(setup: String? = null): WatchSession {
    if (!active && !fromWatch) return WatchSession(problem = setup)
    val watchPhase =
        when {
            !active -> WatchSession.Phase.IDLE
            phase == SessionPhase.CONNECTING -> WatchSession.Phase.CONNECTING
            phase == SessionPhase.ACTING || phase == SessionPhase.THINKING -> WatchSession.Phase.WORKING
            else -> WatchSession.Phase.LISTENING
        }
    return WatchSession(
        phase = watchPhase,
        status =
            when {
                !active -> null
                watchPhase == WatchSession.Phase.LISTENING && phase != SessionPhase.SERVICE_ERROR -> phase.notice
                else -> statusLine.ifBlank { null }
            },
        reply = latestReply,
        replyId = repliedAt,
        problem = if (active) micIssue else setup ?: errorBanner,
        hearsWatch = active && fromWatch,
        canInterrupt = canInterrupt,
        hasScreen = active && detached && watchPhase != WatchSession.Phase.CONNECTING,
    )
}
