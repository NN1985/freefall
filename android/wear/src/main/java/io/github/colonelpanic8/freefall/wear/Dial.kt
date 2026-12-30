package io.github.colonelpanic8.freefall.wear

import androidx.compose.animation.core.Animatable
import androidx.compose.animation.core.FastOutSlowInEasing
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.core.tween
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.remember
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.lerp
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.PathFillType
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.graphics.drawscope.DrawScope
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.graphics.drawscope.withTransform
import androidx.compose.ui.graphics.lerp
import androidx.compose.ui.graphics.vector.PathParser
import androidx.compose.ui.unit.dp
import androidx.compose.ui.util.lerp
import kotlin.math.cos
import kotlin.math.sin

/** Ticks on each side of the dial, 6 degrees apart. The gap at the top leaves room for the clock. */
internal const val DIAL_SIDE = 25

private const val TICK_DEGREES = 6f
private const val BOTTOM = 180f
private const val SWING = 100f
private const val SWING_MILLIS = 1_100
private val BAND = 18.dp

/** Where the mark is centered, as a fraction of the screen. */
internal const val MARK_CENTER = 0.36f
internal const val MARK_SIZE = 0.28f

private const val MARK_PATH =
    "M3,113 L17,73 H6 L13,52 H24 C33,25 47,14 72,14 Q55,27 47,52 H63 Q75,14 105,14 H124 L117,35 H105 Q92,35 87,52 H111 " +
        "L104,73 H80 L74,90 C70,102 60,111 42,113 L56,73 H40 L34,90 C30,102 20,111 3,113 Z"

/**
 * A skydiver's wrist altimeter. Your voice climbs both sides from the bottom, newest first. The orange dot leaves the mark
 * for the dial during a session, swings while Skydive works, and follows [progress] through a long reply.
 */
@Composable
internal fun Dial(
    levels: () -> FloatArray,
    live: Boolean,
    engaged: Boolean,
    working: Boolean,
    showMark: Boolean,
    progress: () -> Float?,
) {
    val mark = remember { PathParser().parsePathString(MARK_PATH).toPath().apply { fillType = PathFillType.EvenOdd } }
    val lit by animateFloatAsState(if (live) 1f else 0f, tween(300), label = "lit")
    val released by animateFloatAsState(
        if (engaged || !showMark) 1f else 0f,
        tween(650, easing = FastOutSlowInEasing),
        label = "released",
    )
    val markAlpha by animateFloatAsState(if (showMark) 1f else 0f, tween(200), label = "mark")
    val swing = remember { Animatable(BOTTOM) }
    LaunchedEffect(working) {
        while (working) {
            swing.animateTo(BOTTOM - SWING, tween(SWING_MILLIS, easing = FastOutSlowInEasing))
            swing.animateTo(BOTTOM + SWING, tween(SWING_MILLIS, easing = FastOutSlowInEasing))
        }
        swing.animateTo(BOTTOM, tween(500))
    }
    Canvas(Modifier.fillMaxSize()) {
        // Scrolled text passes under the dial.
        drawCircle(Color.Black, size.minDimension / 2f - BAND.toPx() / 2, style = Stroke(BAND.toPx()))
        drawTicks(levels(), lit)
        val scale = size.minDimension * MARK_SIZE / 128f
        val origin = Offset(center.x - 64f * scale, size.height * MARK_CENTER - 64f * scale)
        if (markAlpha > 0f) {
            withTransform({
                translate(origin.x, origin.y)
                scale(scale, scale, Offset.Zero)
            }) { drawPath(mark, Colors.primary, alpha = markAlpha) }
        }
        val place = progress()?.let { lerp(BOTTOM - DIAL_SIDE * TICK_DEGREES, BOTTOM + DIAL_SIDE * TICK_DEGREES, it) }
        val onDial = polar(place ?: swing.value, size.minDimension / 2f - 9.dp.toPx())
        val onMark = origin + Offset(96.5f, 98.5f) * scale
        val position = lerp(onMark, onDial, released)
        val radius = lerp(13.5f * scale, 4.5.dp.toPx(), released)
        drawCircle(Color.Black, radius + 2.5.dp.toPx() * released, position)
        drawCircle(Colors.tertiary, radius, position)
    }
}

private fun DrawScope.drawTicks(
    levels: FloatArray,
    lit: Float,
) {
    val outer = size.minDimension / 2f - 4.dp.toPx()
    for (index in 0..DIAL_SIDE) {
        val major = index % 5 == 0
        val level = levels.getOrElse(index) { 0f } * lit * (1f - 0.5f * index / DIAL_SIDE)
        val length = (if (major) 8.dp else 5.dp).toPx() + level * 11.dp.toPx()
        val color = lerp(Colors.outlineVariant, Colors.primary, lit * (0.45f + level).coerceAtMost(1f))
        for (side in if (index == 0) intArrayOf(1) else intArrayOf(-1, 1)) {
            val angle = BOTTOM + side * index * TICK_DEGREES
            drawLine(color, polar(angle, outer), polar(angle, outer - length), 2.dp.toPx(), StrokeCap.Round)
        }
    }
}

/** Degrees run clockwise from the top. */
private fun DrawScope.polar(
    degrees: Float,
    radius: Float,
): Offset {
    val radians = Math.toRadians(degrees.toDouble())
    return center + Offset((sin(radians) * radius).toFloat(), (-cos(radians) * radius).toFloat())
}
