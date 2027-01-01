package io.github.colonelpanic8.freefall.skydive

import java.nio.ByteBuffer
import kotlin.math.sqrt

/** Retain only the smoothed level and whether the current recording saw nonzero samples. */
internal class MicrophoneLevel {
    @Volatile var failed = false

    @Volatile var sampleCount = 0L
        private set

    @Volatile var level = 0f
        private set

    @Volatile var hasSignal = false
        private set

    fun reset() {
        level = 0f
        hasSignal = false
    }

    fun observePcm16(
        buffer: ByteBuffer,
        bytes: Int,
    ) {
        val start = buffer.position()
        val end = minOf(start + bytes, buffer.limit())
        var power = 0.0
        var index = start
        while (index + 1 < end) {
            val sample = (buffer.get(index).toInt() and 255) or (buffer.get(index + 1).toInt() shl 8)
            power += sample * sample
            index += 2
        }
        val count = (index - start) / 2
        if (count > 0) {
            sampleCount++
            if (power > 0) hasSignal = true
            val rms = sqrt(power / count)
            val gated = if (rms < NOISE_FLOOR_RMS) 0f else sqrt(rms / 4000.0).toFloat().coerceAtMost(1f)
            val next = maxOf(level * 0.91f, gated)
            level = if (next < 0.01f) 0f else next
        }
    }

    private companion object {
        // Roughly -58 dBFS noise floor so ambient mic hiss settles cleanly to 0.
        const val NOISE_FLOOR_RMS = 40.0
    }
}
