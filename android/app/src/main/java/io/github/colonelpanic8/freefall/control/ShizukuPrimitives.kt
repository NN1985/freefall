package io.github.colonelpanic8.freefall.control

import android.app.UiAutomation
import android.os.SystemClock
import android.util.Base64
import android.view.Display
import android.view.InputDevice
import android.view.KeyCharacterMap
import android.view.KeyEvent
import android.view.MotionEvent
import androidx.annotation.RequiresApi
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.boolean
import kotlinx.serialization.json.int
import kotlinx.serialization.json.jsonPrimitive

/** Fixed touch, key, text, and navigation primitives injected via UiAutomation inside the Shizuku shell helper. */
@RequiresApi(30)
internal object ShizukuPrimitives {
    private const val TAP_MILLIS = 50L
    private const val FRAME_MILLIS = 16L
    private const val PINCH_SETTLE_MILLIS = 32L
    private val allowedGlobals = setOf(1, 2, 4, 8)
    private val allowedKeys =
        setOf(
            KeyEvent.KEYCODE_ENTER,
            KeyEvent.KEYCODE_MOVE_END,
            KeyEvent.KEYCODE_DEL,
            KeyEvent.KEYCODE_TAB,
            KeyEvent.KEYCODE_DPAD_UP,
            KeyEvent.KEYCODE_DPAD_DOWN,
            KeyEvent.KEYCODE_DPAD_LEFT,
            KeyEvent.KEYCODE_DPAD_RIGHT,
        )

    class Failure(
        detail: String,
        val dispatched: Boolean = false,
        val recoverable: Boolean = true,
    ) : Exception(detail)

    internal interface InputInjector {
        fun injectMotion(event: MotionEvent): Boolean

        fun injectKey(event: KeyEvent): Boolean

        fun performGlobal(action: Int): Boolean
    }

    private class UiAutomationInjector(
        private val automation: UiAutomation,
    ) : InputInjector {
        override fun injectMotion(event: MotionEvent): Boolean = automation.injectInputEvent(event, true)

        override fun injectKey(event: KeyEvent): Boolean = automation.injectInputEvent(event, true)

        override fun performGlobal(action: Int): Boolean = automation.performGlobalAction(action)
    }

    fun run(
        automation: UiAutomation,
        method: String,
        params: JsonObject,
    ) = run(UiAutomationInjector(automation), method, params) { text, clear ->
        automation.editFocusedText(Display.DEFAULT_DISPLAY, text, clear)
    }

    fun run(
        injector: InputInjector,
        method: String,
        params: JsonObject,
        editFocusedText: (String, Boolean) -> Unit,
    ) {
        when (method) {
            "tap" -> {
                val x = params.int("x")
                val y = params.int("y")
                gesture(injector, x, y, x, y, TAP_MILLIS)
            }

            "swipe" -> {
                val duration = params.int("duration").toLong()
                require(duration in 1..2_000) { "Invalid swipe duration" }
                gesture(injector, params.int("startX"), params.int("startY"), params.int("endX"), params.int("endY"), duration)
            }

            "pinch" -> {
                val duration = params.int("duration").toLong()
                require(duration in 1..2_000) { "Invalid pinch duration" }
                pinch(
                    injector,
                    params.int("startAX"),
                    params.int("startAY"),
                    params.int("endAX"),
                    params.int("endAY"),
                    params.int("startBX"),
                    params.int("startBY"),
                    params.int("endBX"),
                    params.int("endBY"),
                    duration,
                )
            }

            "global" -> {
                val action = params.int("action")
                require(action in allowedGlobals) { "Unsupported global action" }
                if (!injector.performGlobal(action)) {
                    throw Failure("the system refused the action", dispatched = false, recoverable = true)
                }
            }

            "keyboard/key" -> {
                val code = params.int("key_code")
                require(code in allowedKeys) { "Unsupported key" }
                val now = SystemClock.uptimeMillis()
                key(injector, KeyEvent(now, now, KeyEvent.ACTION_DOWN, code, 0), dispatched = false)
                try {
                    key(injector, KeyEvent(now, SystemClock.uptimeMillis(), KeyEvent.ACTION_UP, code, 0), dispatched = true)
                } catch (error: Failure) {
                    throw error
                } catch (_: Exception) {
                    throw Failure("the key was only partly delivered", dispatched = true, recoverable = true)
                }
            }

            "keyboard/input" -> {
                input(
                    String(Base64.decode(params.string("base64_text"), Base64.DEFAULT), Charsets.UTF_8),
                    params.getValue("clear").jsonPrimitive.boolean,
                    keyEvents = { KeyCharacterMap.load(KeyCharacterMap.VIRTUAL_KEYBOARD).getEvents(it.toCharArray()) },
                    injectKey = { event ->
                        injector.injectKey(KeyEvent.changeFlags(event, event.flags).apply { source = InputDevice.SOURCE_KEYBOARD })
                    },
                    editFocusedText = editFocusedText,
                )
            }

            else -> {
                throw IllegalArgumentException("Unsupported command")
            }
        }
    }

    private fun gesture(
        injector: InputInjector,
        startX: Int,
        startY: Int,
        endX: Int,
        endY: Int,
        durationMillis: Long,
    ) {
        val downTime = SystemClock.uptimeMillis()
        if (!inject(injector, motion(downTime, downTime, MotionEvent.ACTION_DOWN, startX.toFloat(), startY.toFloat()))) {
            throw Failure("touch was not accepted", dispatched = false, recoverable = true)
        }
        var x = startX.toFloat()
        var y = startY.toFloat()
        try {
            val steps = (durationMillis / FRAME_MILLIS).coerceAtLeast(1)
            val moves = startX != endX || startY != endY
            for (step in 1..steps) {
                val due = downTime + durationMillis * step / steps
                SystemClock.sleep((due - SystemClock.uptimeMillis()).coerceAtLeast(0))
                x = startX + (endX - startX) * step.toFloat() / steps
                y = startY + (endY - startY) * step.toFloat() / steps
                if (moves && (step < steps || steps == 1L)) {
                    check(inject(injector, motion(downTime, SystemClock.uptimeMillis(), MotionEvent.ACTION_MOVE, x, y)))
                }
            }
            check(inject(injector, motion(downTime, SystemClock.uptimeMillis(), MotionEvent.ACTION_UP, x, y)))
        } catch (_: Exception) {
            inject(injector, motion(downTime, SystemClock.uptimeMillis(), MotionEvent.ACTION_CANCEL, x, y))
            throw Failure("the gesture was only partly delivered", dispatched = true, recoverable = true)
        }
    }

    private fun pinch(
        injector: InputInjector,
        startAX: Int,
        startAY: Int,
        endAX: Int,
        endAY: Int,
        startBX: Int,
        startBY: Int,
        endBX: Int,
        endBY: Int,
        durationMillis: Long,
    ) {
        val propA =
            MotionEvent.PointerProperties().apply {
                id = 0
                toolType = MotionEvent.TOOL_TYPE_FINGER
            }
        val propB =
            MotionEvent.PointerProperties().apply {
                id = 1
                toolType = MotionEvent.TOOL_TYPE_FINGER
            }
        val oneProp = arrayOf(propA)
        val twoProps = arrayOf(propA, propB)
        var ax = startAX.toFloat()
        var ay = startAY.toFloat()
        var bx = startBX.toFloat()
        var by = startBY.toFloat()
        var activePointers = 0
        val downTime = SystemClock.uptimeMillis()
        if (!inject(injector, multiMotion(downTime, downTime, MotionEvent.ACTION_DOWN, oneProp, arrayOf(pointerCoords(ax, ay))))) {
            throw Failure("touch was not accepted", dispatched = false, recoverable = true)
        }
        activePointers = 1
        try {
            SystemClock.sleep(FRAME_MILLIS)
            val pointerDown = MotionEvent.ACTION_POINTER_DOWN or (1 shl MotionEvent.ACTION_POINTER_INDEX_SHIFT)
            check(
                inject(
                    injector,
                    multiMotion(
                        downTime,
                        SystemClock.uptimeMillis(),
                        pointerDown,
                        twoProps,
                        arrayOf(pointerCoords(ax, ay), pointerCoords(bx, by)),
                    ),
                ),
            )
            activePointers = 2
            val moveStart = SystemClock.uptimeMillis()
            val steps = (durationMillis / FRAME_MILLIS).coerceAtLeast(1)
            for (step in 1..steps) {
                val due = moveStart + durationMillis * step / steps
                SystemClock.sleep((due - SystemClock.uptimeMillis()).coerceAtLeast(0))
                val fraction = step.toFloat() / steps
                ax = startAX + (endAX - startAX) * fraction
                ay = startAY + (endAY - startAY) * fraction
                bx = startBX + (endBX - startBX) * fraction
                by = startBY + (endBY - startBY) * fraction
                check(
                    inject(
                        injector,
                        multiMotion(
                            downTime,
                            SystemClock.uptimeMillis(),
                            MotionEvent.ACTION_MOVE,
                            twoProps,
                            arrayOf(pointerCoords(ax, ay), pointerCoords(bx, by)),
                        ),
                    ),
                )
            }
            // Hold briefly at the end coordinates so velocity trackers see near-zero release velocity.
            SystemClock.sleep(PINCH_SETTLE_MILLIS)
            check(
                inject(
                    injector,
                    multiMotion(
                        downTime,
                        SystemClock.uptimeMillis(),
                        MotionEvent.ACTION_MOVE,
                        twoProps,
                        arrayOf(pointerCoords(ax, ay), pointerCoords(bx, by)),
                    ),
                ),
            )
            val pointerUp = MotionEvent.ACTION_POINTER_UP or (1 shl MotionEvent.ACTION_POINTER_INDEX_SHIFT)
            check(
                inject(
                    injector,
                    multiMotion(
                        downTime,
                        SystemClock.uptimeMillis(),
                        pointerUp,
                        twoProps,
                        arrayOf(pointerCoords(ax, ay), pointerCoords(bx, by)),
                    ),
                ),
            )
            activePointers = 1
            SystemClock.sleep(FRAME_MILLIS)
            check(
                inject(
                    injector,
                    multiMotion(
                        downTime,
                        SystemClock.uptimeMillis(),
                        MotionEvent.ACTION_UP,
                        oneProp,
                        arrayOf(pointerCoords(ax, ay)),
                    ),
                ),
            )
        } catch (_: Exception) {
            val cancelProps = if (activePointers >= 2) twoProps else oneProp
            val cancelCoords =
                if (activePointers >= 2) {
                    arrayOf(pointerCoords(ax, ay), pointerCoords(bx, by))
                } else {
                    arrayOf(pointerCoords(ax, ay))
                }
            inject(injector, multiMotion(downTime, SystemClock.uptimeMillis(), MotionEvent.ACTION_CANCEL, cancelProps, cancelCoords))
            throw Failure("the pinch gesture was only partly delivered", dispatched = true, recoverable = true)
        }
    }

    private fun pointerCoords(
        x: Float,
        y: Float,
    ) = MotionEvent.PointerCoords().apply {
        this.x = x
        this.y = y
        pressure = 1f
        size = 1f
    }

    private fun multiMotion(
        downTime: Long,
        eventTime: Long,
        action: Int,
        properties: Array<MotionEvent.PointerProperties>,
        coords: Array<MotionEvent.PointerCoords>,
    ) = MotionEvent.obtain(
        downTime,
        eventTime,
        action,
        properties.size,
        properties,
        coords,
        0,
        0,
        1f,
        1f,
        0,
        0,
        InputDevice.SOURCE_TOUCHSCREEN,
        0,
    )

    private fun motion(
        downTime: Long,
        eventTime: Long,
        action: Int,
        x: Float,
        y: Float,
    ) = MotionEvent.obtain(downTime, eventTime, action, x, y, 0).apply { source = InputDevice.SOURCE_TOUCHSCREEN }

    private fun inject(
        injector: InputInjector,
        event: MotionEvent,
    ): Boolean =
        try {
            injector.injectMotion(event)
        } finally {
            event.recycle()
        }

    private fun key(
        injector: InputInjector,
        event: KeyEvent,
        dispatched: Boolean,
    ) {
        val sourced = KeyEvent.changeFlags(event, event.flags).apply { source = InputDevice.SOURCE_KEYBOARD }
        if (!injector.injectKey(sourced)) {
            val detail = if (dispatched) "the key was only partly delivered" else "the key was not accepted"
            throw Failure(detail, dispatched = dispatched, recoverable = true)
        }
    }

    internal fun <T> input(
        text: String,
        clear: Boolean,
        keyEvents: (String) -> Array<T>?,
        injectKey: (T) -> Boolean,
        editFocusedText: (String, Boolean) -> Unit,
    ) {
        val events = if (clear) null else keyEvents(text)
        if (events == null) {
            editFocusedText(text, clear)
            return
        }
        var sentAny = false
        for (event in events) {
            val accepted =
                try {
                    injectKey(event)
                } catch (_: Exception) {
                    throw Failure("typing may have been partly delivered", dispatched = true)
                }
            if (!accepted) {
                val detail = if (sentAny) "typing was only partly delivered" else "typing was not accepted"
                throw Failure(detail, dispatched = sentAny, recoverable = true)
            }
            sentAny = true
        }
    }

    private fun JsonObject.int(key: String) = getValue(key).jsonPrimitive.int

    private fun JsonObject.string(key: String) = getValue(key).jsonPrimitive.content
}
