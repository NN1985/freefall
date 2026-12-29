package io.github.colonelpanic8.freefall.skydive.overlay

import android.content.Context
import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.LinearGradient
import android.graphics.Matrix
import android.graphics.Paint
import android.graphics.Path
import android.graphics.PixelFormat
import android.graphics.PorterDuff
import android.graphics.PorterDuffXfermode
import android.graphics.Rect
import android.graphics.RectF
import android.graphics.Region
import android.graphics.Shader
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.hardware.display.DisplayManager
import android.os.Build
import android.os.SystemClock
import android.provider.Settings
import android.util.TypedValue
import android.view.Display
import android.view.Gravity
import android.view.WindowManager
import android.widget.FrameLayout
import android.widget.TextView
import androidx.annotation.RequiresApi
import androidx.core.graphics.ColorUtils
import androidx.core.graphics.Insets
import androidx.core.graphics.createBitmap
import androidx.core.graphics.toColorInt
import androidx.core.graphics.withTranslation
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import io.github.colonelpanic8.freefall.skydive.InkPoint
import io.github.colonelpanic8.freefall.skydive.InputVisual
import io.github.colonelpanic8.freefall.skydive.ScreenDetail
import io.github.colonelpanic8.freefall.skydive.SkydiveDisplay
import io.github.colonelpanic8.freefall.skydive.SkydiveInk
import kotlin.math.abs
import kotlin.math.hypot
import kotlin.math.roundToInt

/**
 * Window 1: Fullscreen click-through ink, callout cards, leader pins, and live input feedback.
 * Stays at alpha = 0.8f with FLAG_NOT_TOUCHABLE so touches pass through on Android 12+.
 * All calls must run on the main thread.
 */
@RequiresApi(26)
internal class SkydiveInkOverlay(
    context: Context,
    private val display: SkydiveDisplay,
    displayId: Int = Display.DEFAULT_DISPLAY,
    private val detail: () -> ScreenDetail? = { null },
    private val occupiedBounds: () -> Rect? = { null },
    private val onOpened: () -> Unit = {},
) {
    private val windowType = WindowManager.LayoutParams.TYPE_APPLICATION_OVERLAY
    private val windowContext =
        if (Build.VERSION.SDK_INT >= 30) {
            val manager = checkNotNull(context.getSystemService(DisplayManager::class.java))
            val screen = checkNotNull(manager.getDisplay(displayId))
            context.createDisplayContext(screen).createWindowContext(windowType, null)
        } else {
            context
        }
    private val manager = checkNotNull(windowContext.getSystemService(WindowManager::class.java))
    private var view: InkView? = null
    private var marksVisible = true

    val hasMarks: Boolean get() = view?.hasMarks == true

    fun setMarksVisible(visible: Boolean) {
        marksVisible = visible
        view?.setMarksVisible(visible)
    }

    fun apply(command: SkydiveInk): Boolean {
        if (command == SkydiveInk.Clear) {
            view?.clearMarks()
            return true
        }
        val layer = view ?: open() ?: return false
        layer.apply(command as SkydiveInk.Mark)
        return true
    }

    fun showInput(visual: InputVisual): Boolean {
        val layer = view ?: open() ?: return false
        layer.showInput(visual)
        return true
    }

    fun clearMarks() {
        view?.clearMarks()
    }

    fun fadeAndClearMarks() {
        view?.fadeAndClearMarks()
    }

    fun refreshLayout() {
        view?.requestLayout()
    }

    private fun open(): InkView? {
        if (!overlayPermissionGranted(windowContext)) return null
        val layer = InkView(windowContext)
        val params =
            WindowManager
                .LayoutParams(
                    WindowManager.LayoutParams.MATCH_PARENT,
                    WindowManager.LayoutParams.MATCH_PARENT,
                    windowType,
                    WindowManager.LayoutParams.FLAG_NOT_TOUCHABLE or
                        WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE or
                        WindowManager.LayoutParams.FLAG_LAYOUT_IN_SCREEN,
                    PixelFormat.TRANSLUCENT,
                ).apply {
                    gravity = Gravity.TOP or Gravity.START
                    title = "Freefall ink"
                    // Single non-touchable window at 0.8f allows touches through on Android 12+.
                    alpha = 0.8f
                    if (Build.VERSION.SDK_INT >= 30) {
                        fitInsetsTypes = 0
                        layoutInDisplayCutoutMode = WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_ALWAYS
                    }
                }
        try {
            manager.addView(layer, params)
        } catch (_: WindowManager.BadTokenException) {
            return null
        } catch (_: WindowManager.InvalidDisplayException) {
            return null
        } catch (_: SecurityException) {
            return null
        }
        view = layer
        layer.setMarksVisible(marksVisible)
        onOpened()
        return layer
    }

    fun close() {
        val layer = view ?: return
        view = null
        runCatching { manager.removeViewImmediate(layer) }
        layer.dispose()
    }

    private class Label(
        val anchor: InkPoint,
        var color: Int,
        val view: TextView,
    ) {
        val box = Rect()
    }

    private class ActiveFeedback(
        val visual: InputVisual,
        val startedMs: Long,
        val staticMode: Boolean,
    )

    private inner class InkView(
        context: Context,
    ) : FrameLayout(context) {
        private val mapping = this@SkydiveInkOverlay.display
        private val scaleXpx = mapping.screenWidth.toFloat() / mapping.width
        private val scaleYpx = mapping.screenHeight.toFloat() / mapping.height
        private val image = lazy { createBitmap(mapping.width, mapping.height).apply { density = Bitmap.DENSITY_NONE } }
        private val ink by lazy { Canvas(image.value) }
        private val paint =
            Paint(Paint.ANTI_ALIAS_FLAG).apply {
                strokeCap = Paint.Cap.ROUND
                strokeJoin = Paint.Join.ROUND
            }
        private val leaderPaint =
            Paint(Paint.ANTI_ALIAS_FLAG).apply {
                style = Paint.Style.STROKE
                strokeCap = Paint.Cap.ROUND
            }
        private val pinFillPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply { style = Paint.Style.FILL }
        private val pinBorderPaint =
            Paint(Paint.ANTI_ALIAS_FLAG).apply {
                style = Paint.Style.STROKE
                color = Color.WHITE
            }
        private val feedbackPaint =
            Paint(Paint.ANTI_ALIAS_FLAG).apply {
                strokeCap = Paint.Cap.ROUND
                strokeJoin = Paint.Join.ROUND
            }
        private val position = IntArray(2)
        private val labels = mutableListOf<Label>()
        private val feedbacks = mutableListOf<ActiveFeedback>()
        private val room = Rect()
        private val hudLocalRect = Rect()
        private var safe = Insets.NONE
        private val margin = dp(8)
        private var hasStrokes = false
        private var showMarks = true
        private var fadeStartMs: Long? = null
        private val fadePaint = Paint()

        val hasMarks: Boolean get() = hasStrokes || labels.isNotEmpty()

        fun setMarksVisible(visible: Boolean) {
            showMarks = visible
            val viewVisibility = if (visible) VISIBLE else GONE
            labels.forEach { it.view.visibility = viewVisibility }
            invalidate()
        }

        init {
            setWillNotDraw(false)
            importantForAccessibility = IMPORTANT_FOR_ACCESSIBILITY_NO_HIDE_DESCENDANTS
            ViewCompat.setOnApplyWindowInsetsListener(this) { _, insets ->
                safe = insets.getInsets(WindowInsetsCompat.Type.systemBars() or WindowInsetsCompat.Type.displayCutout())
                requestLayout()
                insets
            }
        }

        fun showInput(visual: InputVisual) {
            val animScale =
                runCatching {
                    Settings.Global.getFloat(context.contentResolver, Settings.Global.ANIMATOR_DURATION_SCALE, 1f)
                }.getOrDefault(1f)
            feedbacks += ActiveFeedback(visual, SystemClock.uptimeMillis(), staticMode = animScale == 0f)
            invalidate()
        }

        override fun onMeasure(
            widthMeasureSpec: Int,
            heightMeasureSpec: Int,
        ) {
            val available = (MeasureSpec.getSize(widthMeasureSpec) - safe.left - safe.right - 2 * margin).coerceAtLeast(1)
            val textWidth = minOf(dp(296), available, (available * 3) / 4).coerceAtLeast(minOf(dp(220), available))
            for (label in labels) if (label.view.maxWidth != textWidth) label.view.maxWidth = textWidth
            super.onMeasure(widthMeasureSpec, heightMeasureSpec)
        }

        override fun onLayout(
            changed: Boolean,
            left: Int,
            top: Int,
            right: Int,
            bottom: Int,
        ) {
            getLocationOnScreen(position)
            val leftEdge = safe.left + margin
            val rightEdge = width - safe.right - margin
            val topEdge = safe.top + margin
            val bottomEdge = height - safe.bottom - margin
            room.set(leftEdge, topEdge, rightEdge, bottomEdge)
            val hudLocal =
                occupiedBounds()?.let { hud ->
                    hudLocalRect.set(
                        hud.left - position[0],
                        hud.top - position[1],
                        hud.right - position[0],
                        hud.bottom - position[1],
                    )
                    hudLocalRect
                }
            for (i in labels.indices) {
                val label = labels[i]
                val w = label.view.measuredWidth
                val h = label.view.measuredHeight
                val box = label.box
                if (changed || box.width() != w || box.height() != h || !room.contains(box)) {
                    val x = ((label.anchor.x * scaleXpx).roundToInt() - position[0]).coerceIn(leftEdge, maxOf(leftEdge, rightEdge - w))
                    val y = ((label.anchor.y * scaleYpx).roundToInt() - position[1]).coerceIn(topEdge, maxOf(topEdge, bottomEdge - h))
                    box.set(x, y, x + w, y + h)
                    findClearSpace(box)
                }
                avoidOverlap(box, i, hudLocal, topEdge, bottomEdge)
                label.view.layout(box.left, box.top, box.right, box.bottom)
            }
            invalidate()
        }

        private fun findClearSpace(box: Rect) {
            val frame = detail() ?: return
            val w = box.width()
            val h = box.height()
            val x = box.left
            val y = box.top

            fun edges(
                left: Int,
                top: Int,
            ): Int {
                val screenX = left + position[0]
                val screenY = top + position[1]
                return frame.count(screenX, screenY, screenX + w, screenY + h)
            }
            val initial = edges(x, y)
            if (initial == 0) return
            val distance = dp(80)
            val step = dp(4).coerceAtLeast(1)
            var best = initial.toFloat()

            fun consider(
                left: Int,
                top: Int,
                penalty: Float,
            ) {
                if (!room.contains(left, top, left + w, top + h)) return
                val score = edges(left, top) + penalty
                if (score < best) {
                    best = score
                    box.offsetTo(left, top)
                }
            }
            for (d in step..distance step step) {
                val penalty = initial * 0.5f * d / distance
                if (best <= penalty) break
                consider(maxOf(room.left, x - d), y, penalty)
                consider(minOf(room.right - w, x + d), y, penalty)
                consider(x, y - d, penalty)
                consider(x, y + d, penalty)
            }
        }

        private fun avoidOverlap(
            box: Rect,
            placed: Int,
            hudBox: Rect?,
            top: Int,
            bottom: Int,
        ) {
            val obstacles =
                buildList {
                    for (i in 0 until placed) add(labels[i].box)
                    if (hudBox != null && !hudBox.isEmpty) add(hudBox)
                }

            fun overlaps() = obstacles.any { Rect.intersects(it, box) }
            if (!overlaps()) return
            val preferred = box.top
            var nearest = preferred
            var distance = Int.MAX_VALUE
            for (other in obstacles) {
                for (side in 0..1) {
                    val y = if (side == 0) other.bottom + margin else other.top - margin - box.height()
                    if (y < top || y + box.height() > bottom || abs(y - preferred) >= distance) continue
                    box.offsetTo(box.left, y)
                    if (!overlaps()) {
                        nearest = y
                        distance = abs(y - preferred)
                    }
                }
            }
            box.offsetTo(box.left, nearest)
        }

        override fun onDraw(canvas: Canvas) {
            var needsFrame = false
            val fadeAlpha =
                fadeStartMs?.let { started ->
                    val elapsed = SystemClock.uptimeMillis() - started
                    if (elapsed >= FADE_CLEAR_MILLIS) {
                        clearMarks()
                        0f
                    } else {
                        needsFrame = true
                        val remaining = (1f - elapsed.toFloat() / FADE_CLEAR_MILLIS).coerceIn(0f, 1f)
                        labels.forEach { it.view.alpha = remaining }
                        remaining
                    }
                } ?: 1f
            if (showMarks && image.isInitialized() && fadeAlpha > 0f) {
                fadePaint.alpha = (fadeAlpha * 255f).roundToInt().coerceIn(0, 255)
                canvas.withTranslation(-position[0].toFloat(), -position[1].toFloat()) {
                    scale(scaleXpx, scaleYpx)
                    drawBitmap(image.value, 0f, 0f, if (fadeAlpha < 1f) fadePaint else null)
                }
            }
            if (showMarks && fadeAlpha > 0f) drawLeaders(canvas, fadeAlpha)
            if (drawFeedbacks(canvas) || needsFrame) {
                postInvalidateOnAnimation()
            }
        }

        private fun drawLeaders(
            canvas: Canvas,
            alphaScale: Float,
        ) {
            val threshold = dpF(6f)
            val pinRadius = dpF(5.5f)
            leaderPaint.strokeWidth = dpF(1.5f)
            pinBorderPaint.strokeWidth = dpF(1.5f)
            for (label in labels) {
                val ax = label.anchor.x * scaleXpx - position[0]
                val ay = label.anchor.y * scaleYpx - position[1]
                val box = label.box
                if (box.isEmpty) continue
                val nx = ax.coerceIn(box.left.toFloat(), box.right.toFloat())
                val ny = ay.coerceIn(box.top.toFloat(), box.bottom.toFloat())
                val dist = hypot(ax - nx, ay - ny)
                if (dist <= threshold) continue
                leaderPaint.color = ColorUtils.setAlphaComponent(label.color, (210 * alphaScale).roundToInt().coerceIn(0, 255))
                canvas.drawLine(ax, ay, nx, ny, leaderPaint)
                pinFillPaint.color = ColorUtils.setAlphaComponent(label.color, (255 * alphaScale).roundToInt().coerceIn(0, 255))
                pinBorderPaint.color = ColorUtils.setAlphaComponent(Color.WHITE, (255 * alphaScale).roundToInt().coerceIn(0, 255))
                canvas.drawCircle(ax, ay, pinRadius, pinFillPaint)
                canvas.drawCircle(ax, ay, pinRadius, pinBorderPaint)
            }
        }

        private fun drawFeedbacks(canvas: Canvas): Boolean {
            if (feedbacks.isEmpty()) return false
            val now = SystemClock.uptimeMillis()
            val iterator = feedbacks.iterator()
            var anyAlive = false
            while (iterator.hasNext()) {
                val item = iterator.next()
                val elapsed = now - item.startedMs
                val alive =
                    if (item.staticMode) {
                        drawStaticFeedback(canvas, item.visual, elapsed)
                    } else {
                        when (val visual = item.visual) {
                            is InputVisual.Tap -> {
                                if (visual.longPress) {
                                    drawLongPress(canvas, visual, elapsed)
                                } else {
                                    drawTapRipple(canvas, visual.at.x.toFloat(), visual.at.y.toFloat(), elapsed)
                                }
                            }

                            is InputVisual.Swipe -> {
                                drawSwipe(canvas, visual, elapsed)
                            }

                            is InputVisual.Pinch -> {
                                drawPinch(canvas, visual, elapsed)
                            }
                        }
                    }
                if (alive) anyAlive = true else iterator.remove()
            }
            return anyAlive
        }

        private fun drawStaticFeedback(
            canvas: Canvas,
            visual: InputVisual,
            elapsed: Long,
        ): Boolean {
            if (elapsed >= 300L) return false
            val points =
                when (visual) {
                    is InputVisual.Tap -> {
                        listOf(visual.at.x.toFloat() to visual.at.y.toFloat())
                    }

                    is InputVisual.Swipe -> {
                        listOf(visual.end.x.toFloat() to visual.end.y.toFloat())
                    }

                    is InputVisual.Pinch -> {
                        listOf(
                            visual.endA.x.toFloat() to visual.endA.y.toFloat(),
                            visual.endB.x.toFloat() to visual.endB.y.toFloat(),
                        )
                    }
                }
            feedbackPaint.shader = null
            for ((sx, sy) in points) {
                val x = sx - position[0]
                val y = sy - position[1]
                feedbackPaint.style = Paint.Style.STROKE
                feedbackPaint.strokeWidth = dpF(3f)
                feedbackPaint.color = OverlayPalette.FEEDBACK_RING
                canvas.drawCircle(x, y, dpF(20f), feedbackPaint)
                feedbackPaint.style = Paint.Style.FILL
                feedbackPaint.color = OverlayPalette.FEEDBACK_DOT
                canvas.drawCircle(x, y, dpF(7f), feedbackPaint)
            }
            return true
        }

        private fun drawTapRipple(
            canvas: Canvas,
            screenX: Float,
            screenY: Float,
            elapsed: Long,
        ): Boolean {
            if (elapsed >= 560L) return false
            val x = screenX - position[0]
            val y = screenY - position[1]
            feedbackPaint.shader = null
            if (elapsed < 460L) {
                val t = (elapsed / 460f).coerceIn(0f, 1f)
                val eased = 1f - (1f - t) * (1f - t)
                val radius = dpF(10f + 20f * eased)
                val alpha = ((1f - t) * 255f).roundToInt().coerceIn(0, 255)
                feedbackPaint.style = Paint.Style.STROKE
                feedbackPaint.strokeWidth = dpF(3f)
                feedbackPaint.color = ColorUtils.setAlphaComponent(OverlayPalette.FEEDBACK_RING, alpha)
                canvas.drawCircle(x, y, radius, feedbackPaint)
            }
            val dotAlpha =
                if (elapsed < 380L) {
                    255
                } else {
                    ((1f - (elapsed - 380f) / 180f) * 255f).roundToInt().coerceIn(0, 255)
                }
            val dotRadius = dpF(7f)
            feedbackPaint.style = Paint.Style.FILL
            feedbackPaint.color = ColorUtils.setAlphaComponent(OverlayPalette.FEEDBACK_DOT, dotAlpha)
            canvas.drawCircle(x, y, dotRadius, feedbackPaint)
            feedbackPaint.style = Paint.Style.STROKE
            feedbackPaint.strokeWidth = dpF(1.5f)
            feedbackPaint.color = ColorUtils.setAlphaComponent(Color.WHITE, dotAlpha)
            canvas.drawCircle(x, y, dotRadius, feedbackPaint)
            return true
        }

        private fun drawLongPress(
            canvas: Canvas,
            tap: InputVisual.Tap,
            elapsed: Long,
        ): Boolean {
            val pressMs = 1_000L
            if (elapsed < pressMs) {
                val x = tap.at.x.toFloat() - position[0]
                val y = tap.at.y.toFloat() - position[1]
                val radius = dpF(24f)
                val sweep = 360f * (elapsed.toFloat() / pressMs).coerceIn(0f, 1f)
                feedbackPaint.shader = null
                feedbackPaint.style = Paint.Style.STROKE
                feedbackPaint.strokeWidth = dpF(3f)
                feedbackPaint.color = ColorUtils.setAlphaComponent(OverlayPalette.FEEDBACK_RING, 230)
                canvas.drawArc(RectF(x - radius, y - radius, x + radius, y + radius), -90f, sweep, false, feedbackPaint)
                feedbackPaint.style = Paint.Style.FILL
                feedbackPaint.color = OverlayPalette.FEEDBACK_DOT
                canvas.drawCircle(x, y, dpF(7f), feedbackPaint)
                feedbackPaint.style = Paint.Style.STROKE
                feedbackPaint.strokeWidth = dpF(1.5f)
                feedbackPaint.color = Color.WHITE
                canvas.drawCircle(x, y, dpF(7f), feedbackPaint)
                return true
            }
            return drawTapRipple(canvas, tap.at.x.toFloat(), tap.at.y.toFloat(), elapsed - pressMs)
        }

        private fun drawPinch(
            canvas: Canvas,
            pinch: InputVisual.Pinch,
            elapsed: Long,
        ): Boolean {
            val a = drawSwipe(canvas, InputVisual.Swipe(pinch.startA, pinch.endA, pinch.durationMs), elapsed)
            val b = drawSwipe(canvas, InputVisual.Swipe(pinch.startB, pinch.endB, pinch.durationMs), elapsed)
            return a || b
        }

        private fun drawSwipe(
            canvas: Canvas,
            swipe: InputVisual.Swipe,
            elapsed: Long,
        ): Boolean {
            val moveMs = swipe.durationMs.toLong().coerceAtLeast(180L)
            val fadeMs = 360L
            if (elapsed >= moveMs + fadeMs) return false
            val x0 = swipe.start.x.toFloat() - position[0]
            val y0 = swipe.start.y.toFloat() - position[1]
            val x1 = swipe.end.x.toFloat() - position[0]
            val y1 = swipe.end.y.toFloat() - position[1]
            val moveT = (elapsed.toFloat() / moveMs).coerceIn(0f, 1f)
            val cx = x0 + (x1 - x0) * moveT
            val cy = y0 + (y1 - y0) * moveT
            val fade = if (elapsed <= moveMs) 1f else (1f - (elapsed - moveMs).toFloat() / fadeMs).coerceIn(0f, 1f)
            val blueAlpha = (217f * fade).roundToInt().coerceIn(0, 255)
            feedbackPaint.style = Paint.Style.STROKE
            feedbackPaint.strokeWidth = dpF(7f)
            feedbackPaint.shader =
                LinearGradient(
                    x0,
                    y0,
                    cx,
                    cy,
                    ColorUtils.setAlphaComponent(OverlayPalette.FEEDBACK_RING, 0),
                    ColorUtils.setAlphaComponent(OverlayPalette.FEEDBACK_RING, blueAlpha),
                    Shader.TileMode.CLAMP,
                )
            canvas.drawLine(x0, y0, cx, cy, feedbackPaint)
            feedbackPaint.shader = null
            val headAlpha = (255f * fade).roundToInt().coerceIn(0, 255)
            val headRadius = dpF(8f)
            feedbackPaint.style = Paint.Style.FILL
            feedbackPaint.color = ColorUtils.setAlphaComponent(OverlayPalette.FEEDBACK_DOT, headAlpha)
            canvas.drawCircle(cx, cy, headRadius, feedbackPaint)
            feedbackPaint.style = Paint.Style.STROKE
            feedbackPaint.strokeWidth = dpF(1.5f)
            feedbackPaint.color = ColorUtils.setAlphaComponent(Color.WHITE, headAlpha)
            canvas.drawCircle(cx, cy, headRadius, feedbackPaint)
            if (elapsed > moveMs) {
                drawTapRipple(canvas, swipe.end.x.toFloat(), swipe.end.y.toFloat(), elapsed - moveMs)
            }
            return true
        }

        fun apply(mark: SkydiveInk.Mark) {
            if (fadeStartMs != null) {
                clearMarks()
            }
            val first = mark.points.first()
            val color = color(mark.color)
            if (mark.label != null) {
                renderLabel(checkNotNull(mark.label), first, mark.size, color)
                return
            }
            val path = Path()
            paint.color = color
            paint.xfermode = if (mark.erase) PorterDuffXfermode(PorterDuff.Mode.CLEAR) else null
            if (mark.points.size == 1) {
                paint.style = Paint.Style.FILL
                path.addCircle(first.x, first.y, mark.size / 2, Path.Direction.CW)
            } else {
                paint.strokeWidth = mark.size
                paint.style = Paint.Style.STROKE
                path.moveTo(first.x, first.y)
                for (i in 1 until mark.points.size) path.lineTo(mark.points[i].x, mark.points[i].y)
            }
            ink.drawPath(path, paint)
            if (!mark.erase) hasStrokes = true
            if (mark.erase && labels.isNotEmpty()) eraseLabels(path)
            paint.xfermode = null
            invalidate()
        }

        private fun eraseLabels(path: Path) {
            val swept = Path()
            paint.getFillPath(path, swept)
            swept.transform(
                Matrix().apply {
                    setScale(scaleXpx, scaleYpx)
                    postTranslate(-position[0].toFloat(), -position[1].toFloat())
                },
            )
            val overlap = Region()
            labels.removeAll { label ->
                val hit = overlap.setPath(swept, Region(label.box))
                if (hit) removeView(label.view)
                hit
            }
            invalidate()
        }

        private fun renderLabel(
            text: String,
            at: InkPoint,
            size: Float,
            color: Int,
        ) {
            val existing = labels.firstOrNull { it.anchor == at }
            existing?.color = color
            val labelView =
                existing?.view ?: TextView(context).also {
                    it.includeFontPadding = false
                    it.setPadding(dp(12), dp(8), dp(12), dp(8))
                    it.visibility = if (showMarks) VISIBLE else GONE
                    labels.add(Label(at, color, it))
                    addView(it, LayoutParams(LayoutParams.WRAP_CONTENT, LayoutParams.WRAP_CONTENT))
                }
            val multiLine = text.length > 42 || '\n' in text
            labelView.text = text
            val metrics = resources.displayMetrics
            if (multiLine) {
                labelView.typeface = Typeface.create("sans-serif-medium", Typeface.NORMAL)
                labelView.setTextSize(TypedValue.COMPLEX_UNIT_SP, 15f)
                labelView.setLineSpacing(dpF(3f), 1f)
            } else {
                labelView.typeface = Typeface.create("sans-serif", Typeface.BOLD)
                val min = TypedValue.applyDimension(TypedValue.COMPLEX_UNIT_SP, 15f, metrics)
                val max = TypedValue.applyDimension(TypedValue.COMPLEX_UNIT_SP, 22f, metrics)
                labelView.setTextSize(TypedValue.COMPLEX_UNIT_PX, (size * scaleYpx).coerceIn(min, max))
                labelView.setLineSpacing(0f, 1f)
            }
            val bright = ColorUtils.calculateLuminance(color) >= 0.22
            labelView.setTextColor(if (bright) OverlayPalette.TEXT else OverlayPalette.DARK_TEXT)
            labelView.background =
                GradientDrawable().apply {
                    setColor(if (bright) OverlayPalette.SURFACE else OverlayPalette.LIGHT_CARD)
                    setStroke(dpF(1.5f).roundToInt().coerceAtLeast(1), color)
                    cornerRadius = dpF(if (multiLine) 14f else 12f)
                }
            requestLayout()
            invalidate()
        }

        fun fadeAndClearMarks() {
            if (!hasMarks || fadeStartMs != null) return
            fadeStartMs = SystemClock.uptimeMillis()
            postInvalidateOnAnimation()
        }

        fun clearMarks() {
            fadeStartMs = null
            labels.forEach { removeView(it.view) }
            labels.clear()
            hasStrokes = false
            if (image.isInitialized()) image.value.eraseColor(Color.TRANSPARENT)
            invalidate()
        }

        fun dispose() {
            feedbacks.clear()
            if (image.isInitialized()) image.value.recycle()
        }

        private fun dp(value: Int) = (value * resources.displayMetrics.density).roundToInt()

        private fun dpF(value: Float) = value * resources.displayMetrics.density

        private fun color(name: String): Int {
            val value = name.trim().lowercase()
            return OverlayPalette.INK_PALETTE[value]
                ?: if (value.matches(HEX_COLOR)) {
                    val argb =
                        if (value.length == 9) {
                            // Input is CSS #RRGGBBAA; Android toColorInt expects #AARRGGBB.
                            "#${value.substring(7, 9)}${value.substring(1, 7)}"
                        } else {
                            value
                        }
                    argb.toColorInt()
                } else {
                    OverlayPalette.BLUE
                }
        }
    }

    private companion object {
        const val FADE_CLEAR_MILLIS = 180L
        val HEX_COLOR = Regex("#[0-9a-f]{6}([0-9a-f]{2})?")
    }
}
