package io.github.colonelpanic8.freefall.skydive

import io.github.colonelpanic8.freefall.control.PortalCommand
import io.github.colonelpanic8.freefall.control.ScreenPoint
import kotlinx.coroutines.channels.ReceiveChannel

/** Maps video pixels to the screen. Rotating or folding the phone replaces it. */
data class SkydiveDisplay(
    val width: Int,
    val height: Int,
    val screenWidth: Int,
    val screenHeight: Int,
) {
    init {
        require(width > 0 && height > 0 && screenWidth > 0 && screenHeight > 0)
    }
}

fun interface SkydiveSignaler {
    suspend fun answer(
        offer: String,
        goal: String,
        display: SkydiveDisplay,
        supportsPinch: Boolean,
    ): String
}

/** Brief visual cue rendered on the click-through overlay when Skydive performs a touch action. */
sealed interface InputVisual {
    data class Tap(
        val at: ScreenPoint,
        val longPress: Boolean = false,
    ) : InputVisual

    data class Swipe(
        val start: ScreenPoint,
        val end: ScreenPoint,
        val durationMs: Int,
    ) : InputVisual

    data class Pinch(
        val startA: ScreenPoint,
        val endA: ScreenPoint,
        val startB: ScreenPoint,
        val endB: ScreenPoint,
        val durationMs: Int,
        val zoomIn: Boolean,
    ) : InputVisual
}

/** A live Skydive screen session. */
interface SkydiveSession {
    val backend: String

    /** Size of the latest video image. Changes only while [visibleSinceMillis] is null. */
    val display: SkydiveDisplay
    val events: ReceiveChannel<String>

    /** Whether the active control route supports local @ff pinch-to-zoom gestures. */
    val supportsPinch: Boolean get() = false

    /** Whether this session controls a TV, which has a pointer and remote buttons instead of touch. */
    val television: Boolean get() = false

    /** Why the user cannot be heard, or null while the microphone is streaming. */
    val microphoneProblem: String? get() = "This session has no microphone."

    /** A locally observed problem delivering the screen or microphone to the service. */
    val streamProblem: String? get() = null

    /**
     * When the current screen came into view, in uptime milliseconds. Leaving Freefall or resizing the screen changes it.
     * Null pauses commands until the target app is visible and has supplied a frame.
     */
    val visibleSinceMillis: Long? get() = 0L

    /** Whether the user has Freefall open over the app being controlled. */
    val pausedByUser: Boolean get() = false

    /** Converts the capture time Skydive reports for a frame to uptime milliseconds. */
    fun captureMillis(ntpMillis: Long): Long

    /** Text can still be delivered in Freefall when the overlay is unavailable. */
    val overlayProblem: String? get() = "Freefall is open".takeIf { visibleSinceMillis == null }

    /** Service status labels are independent of positioned ink. */
    suspend fun showLabel(text: String?) {}

    /** Latest full reply text for the overlay HUD pill peek card. */
    suspend fun showReply(text: String?) {}

    /** A direct answer to the user, as opposed to a progress label. */
    suspend fun showAnswer(text: String) {}

    /** A remote hangup is informational. Failures stay visible until dismissed. */
    suspend fun showStopReason(
        reason: String,
        isError: Boolean,
    ) {}

    /** Optional visual touch feedback on the click-through layer. */
    suspend fun showInput(visual: InputVisual) {}

    /** A pointer action needs an image captured after the previous input was delivered. */
    val frameAfterInput: Boolean get() = true

    /** Returns why nothing was drawn, or null once the mark is on screen. */
    suspend fun draw(ink: SkydiveInk): String? = "Drawing is unavailable."

    suspend fun connect(goal: String): SkydiveDisplay

    fun interrupt()

    /** Discard the previous command channel and negotiate a fresh, empty conversation. */
    suspend fun reconnect(): SkydiveDisplay

    suspend fun stream()

    fun send(event: String): Boolean

    fun moveCursor(
        x: Int,
        y: Int,
    )

    suspend fun perform(
        command: PortalCommand,
        current: () -> Boolean = { true },
    ): Boolean

    suspend fun close()
}

open class SkydiveFailure(
    message: String,
    val inputUncertain: Boolean = false,
) : Exception(message)

open class SkydiveRejected(
    val reason: String,
) : IllegalArgumentException(reason)

/** A command that relies on the pointer's position arrived after the screen changed size. */
class SkydivePointerLost : SkydiveRejected("the screen changed size and the pointer has no position on it yet")

class SkydiveDisconnected : SkydiveFailure("Skydive disconnected before reporting a result.")
