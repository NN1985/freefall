package io.github.colonelpanic8.freefall.tv

import android.graphics.BitmapFactory
import io.github.colonelpanic8.freefall.auth.str
import io.github.colonelpanic8.freefall.control.PortalCommand
import io.github.colonelpanic8.freefall.control.PortalCommandFailure
import io.github.colonelpanic8.freefall.control.ScreenPoint
import io.github.colonelpanic8.freefall.control.ScreenPrimitives
import io.github.colonelpanic8.freefall.control.ScreenTransport
import io.github.colonelpanic8.freefall.skydive.ScreenFrame
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.delay
import kotlinx.coroutines.job
import kotlinx.coroutines.joinAll
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.int
import kotlinx.serialization.json.put
import java.io.IOException
import java.util.Base64
import kotlin.math.abs
import kotlin.math.sign

/** Drives a paired TV with the same primitives Freefall uses for the phone. Coordinates are 1920x1080. */
internal class LgTvControl(
    private val client: SsapClient,
    private val toasts: () -> Boolean = { false },
    private val nanoTime: () -> Long = System::nanoTime,
) : ScreenTransport {
    private val background = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    private var pointer: ScreenPoint? = null
    private var pointerMovedAt = 0L
    private var lastToast: String? = null
    private var lastToastAt = 0L

    suspend fun open() = client.connect()

    suspend fun close() {
        try {
            withTimeoutOrNull(LAST_TOAST_MILLIS) {
                background.coroutineContext.job.children
                    .toList()
                    .joinAll()
            }
        } finally {
            background.cancel()
            withContext(NonCancellable + Dispatchers.IO) { client.close() }
        }
    }

    /** Switching apps or inputs can briefly refuse a screenshot, so one miss does not end the session. */
    override suspend fun screenshot(): ByteArray {
        repeat(CAPTURE_ATTEMPTS - 1) {
            try {
                return client.screenshot()
            } catch (error: TvOff) {
                throw error
            } catch (_: TvRejected) {
                delay(CAPTURE_RETRY_MILLIS)
            } catch (_: IOException) {
                delay(CAPTURE_RETRY_MILLIS)
            }
        }
        return client.screenshot()
    }

    suspend fun frame(): ScreenFrame {
        val image = screenshot()
        val bitmap = BitmapFactory.decodeByteArray(image, 0, image.size) ?: throw IOException("The TV sent an unreadable screenshot.")
        return ScreenFrame.fixed(bitmap, FRAME_WIDTH, FRAME_HEIGHT, WIDTH, HEIGHT)
    }

    /** Shows a reply on the TV without holding up the session. */
    fun toast(text: String) {
        val message =
            text
                .filterNot(Char::isISOControl)
                .replace(Regex("\\s+"), " ")
                .trim()
                .let { if (it.length > TOAST_LIMIT) it.take(TOAST_LIMIT - 1) + "…" else it }
        val now = nanoTime()
        if (!toasts() || message.isEmpty() || (message == lastToast && now - lastToastAt < TOAST_DEDUP_NANOS)) return
        lastToast = message
        lastToastAt = now
        background.launch {
            runCatching { client.request("ssap://system.notifications/createToast", buildJsonObject { put("message", message) }) }
        }
    }

    override suspend fun command(
        command: PortalCommand,
        canRetry: () -> Boolean,
    ): Boolean {
        if (!canRetry()) return false
        try {
            with(command.params) {
                when (command.method) {
                    "tap" -> {
                        move(point("x", "y"))
                        delay(HOVER_MILLIS)
                        client.pointer("type:click\n\n")
                    }

                    "swipe" -> {
                        drag(point("startX", "startY"), point("endX", "endY"))
                    }

                    "scroll" -> {
                        move(point("x", "y"))
                        client.pointer("type:scroll\ndx:${number("dx") * 2}\ndy:${number("dy") * 3}\n\n")
                    }

                    "global" -> {
                        when (number("action")) {
                            ScreenPrimitives.GLOBAL_BACK -> button("BACK")
                            ScreenPrimitives.GLOBAL_HOME -> button("HOME")
                            else -> refuse("the TV has no such control")
                        }
                    }

                    "keyboard/key" -> {
                        key(number("key_code"))
                    }

                    "keyboard/input" -> {
                        type(String(Base64.getDecoder().decode(str("base64_text").orEmpty())))
                    }

                    ScreenPrimitives.REMOTE_BUTTON -> {
                        button(str("name").orEmpty())
                    }

                    else -> {
                        refuse("the TV does not support ${command.method}")
                    }
                }
            }
        } catch (error: TvRejected) {
            refuse(error.message.orEmpty())
        }
        return true
    }

    private fun refuse(detail: String): Nothing = throw PortalCommandFailure(detail, dispatched = false)

    private suspend fun button(name: String) = client.pointer("type:button\nname:$name\n\n")

    private suspend fun key(code: Int) {
        when (code) {
            KEYCODE_BACKSPACE -> client.request("$IME/deleteCharacters", buildJsonObject { put("count", 1) })
            else -> button(REMOTE_KEYS[code] ?: refuse("the TV has no such key"))
        }
    }

    private suspend fun type(text: String) {
        val line = text.trimEnd('\r', '\n')
        if (line.isNotEmpty()) {
            client.request(
                "$IME/insertText",
                buildJsonObject {
                    put("text", line)
                    // webOS 26 rejects the integer form of this flag.
                    put("replace", false)
                },
            )
        }
        if (line.length != text.length) client.request("$IME/sendEnterKey")
    }

    private suspend fun drag(
        start: ScreenPoint,
        end: ScreenPoint,
    ) {
        move(start)
        try {
            client.pointer(moveFrame(0, 0, down = true))
            move(end, down = true)
        } finally {
            client.pointerIfOpen(moveFrame(0, 0, down = false))
        }
    }

    /** The TV accepts only relative motion and never reports the pointer, so start from a known corner. */
    private suspend fun move(
        target: ScreenPoint,
        down: Boolean = false,
    ) {
        val idle = nanoTime() - pointerMovedAt > RECALIBRATE_NANOS
        val from =
            pointer?.takeIf { down || !idle } ?: ScreenPoint(0, 0).also {
                repeat(CORNER_STEPS) { step(-LARGE.delta, -LARGE.delta, down = false) }
            }
        // If this is interrupted the position is unknown, and the next move starts from the corner again.
        pointer = null
        val xs = pointerSteps(target.x - from.x)
        val ys = pointerSteps(target.y - from.y)
        for (i in 0 until maxOf(xs.size, ys.size)) {
            step(xs.getOrNull(i)?.delta ?: 0, ys.getOrNull(i)?.delta ?: 0, down)
        }
        pointer = ScreenPoint(from.x + xs.sumOf { it.pixels }, from.y + ys.sumOf { it.pixels })
        pointerMovedAt = nanoTime()
    }

    private suspend fun step(
        dx: Int,
        dy: Int,
        down: Boolean,
    ) {
        client.pointer(moveFrame(dx, dy, down))
        delay(STEP_MILLIS)
    }

    private fun moveFrame(
        dx: Int,
        dy: Int,
        down: Boolean,
    ) = "type:move\ndx:$dx\ndy:$dy\ndown:${if (down) 1 else 0}\n\n"

    private fun JsonObject.number(key: String) = (getValue(key) as JsonPrimitive).int

    private fun JsonObject.point(
        x: String,
        y: String,
    ) = ScreenPoint(number(x), number(y))

    companion object {
        const val WIDTH = 1920
        const val HEIGHT = 1080

        /** The TV's 960x540 screenshots, rounded to the encoder's 16 pixel blocks. */
        private const val FRAME_WIDTH = 960
        private const val FRAME_HEIGHT = 544
        private const val CAPTURE_ATTEMPTS = 3
        private const val CAPTURE_RETRY_MILLIS = 400L
        private const val HOVER_MILLIS = 60L
        private const val STEP_MILLIS = 5L
        private const val TOAST_LIMIT = 160
        private const val TOAST_DEDUP_NANOS = 3_000_000_000L
        private const val LAST_TOAST_MILLIS = 1_000L
        private const val KEYCODE_BACKSPACE = 67
        private const val IME = "ssap://com.webos.service.ime"

        /** Someone may have moved the pointer with the TV's own remote. */
        private const val RECALIBRATE_NANOS = 30_000_000_000L
        private const val CORNER_STEPS = WIDTH / 58 + 3
        private val REMOTE_KEYS = mapOf(66 to "ENTER", 61 to "RIGHT", 19 to "UP", 20 to "DOWN", 21 to "LEFT", 22 to "RIGHT")
    }
}

internal data class PointerStep(
    val delta: Int,
    val pixels: Int,
)

/** Pointer acceleration measured on webOS 26: a delta of 50 moves 58 pixels and 5 moves 11. */
private val LARGE = PointerStep(50, 58)
private val MEDIUM = PointerStep(5, 11)

internal fun pointerSteps(distance: Int): List<PointerStep> =
    buildList {
        val direction = distance.sign
        var left = abs(distance)

        fun take(step: PointerStep) {
            add(PointerStep(direction * step.delta, direction * step.pixels))
            left -= step.pixels
        }
        while (left >= LARGE.pixels) take(LARGE)
        while (left >= MEDIUM.pixels) take(MEDIUM)
        val fine = (left / 2).coerceAtMost(MEDIUM.delta - 1)
        if (fine > 0) take(PointerStep(fine, fine * 2))
    }
