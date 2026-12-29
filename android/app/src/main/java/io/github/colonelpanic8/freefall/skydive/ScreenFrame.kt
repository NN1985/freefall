package io.github.colonelpanic8.freefall.skydive

import android.graphics.Bitmap
import android.os.Build
import androidx.core.graphics.scale
import java.io.Closeable
import kotlin.math.sqrt

internal data class FrameStamp(
    val sequence: Long,
    val timestampNanos: Long,
    val lastInputSequence: Long,
    val lastInputNanos: Long,
) {
    val fresh: Boolean
        get() = lastInputNanos == 0L || (sequence > lastInputSequence && timestampNanos > lastInputNanos)
}

internal class ScreenFrame(
    val bitmap: Bitmap,
    screenWidth: Int,
    screenHeight: Int,
    val stamp: FrameStamp? = null,
) : Closeable {
    val display = SkydiveDisplay(bitmap.width, bitmap.height, screenWidth, screenHeight)

    override fun close() = bitmap.recycle()

    companion object {
        /** Fit H.264 baseline level 3.1 frame budget (including foldables). Takes ownership of [source]. */
        fun scaled(source: Bitmap): ScreenFrame {
            val w = source.width
            val h = source.height
            val scale = minOf(1.0, 1280.0 / w, 1280.0 / h, sqrt(1280.0 * 720 / (w.toDouble() * h)))

            fun aligned(size: Int) = (size * scale / 16).toInt().coerceAtLeast(1) * 16
            var resized = source.scale(aligned(w), aligned(h))
            if (resized !== source) source.recycle()
            if (Build.VERSION.SDK_INT >= 26 && resized.config == Bitmap.Config.HARDWARE) {
                val hardware = resized
                resized = hardware.copy(Bitmap.Config.ARGB_8888, false)
                hardware.recycle()
            }
            return ScreenFrame(resized, w, h)
        }

        /** Uses one size for the whole session, whatever the source sends. Takes ownership of [source]. */
        fun fixed(
            source: Bitmap,
            width: Int,
            height: Int,
            screenWidth: Int,
            screenHeight: Int,
        ): ScreenFrame {
            var resized = source.scale(width, height)
            if (resized !== source) source.recycle()
            if (Build.VERSION.SDK_INT >= 26 && resized.config == Bitmap.Config.HARDWARE) {
                val hardware = resized
                resized = hardware.copy(Bitmap.Config.ARGB_8888, false)
                hardware.recycle()
            }
            return ScreenFrame(resized, screenWidth, screenHeight)
        }
    }
}
