package io.github.colonelpanic8.freefall.watch

import java.nio.ByteBuffer
import kotlin.math.sqrt

/**
 * Holds audio arriving from the watch until WebRTC asks for it. The user can talk while the session is still connecting,
 * so playback starts behind and catches up by shortening pauses.
 */
internal class WatchMicrophone {
    private val lock = Any()
    private val frames = ArrayDeque<ByteArray>()
    private var partial = ByteArray(FRAME_BYTES)
    private var partialSize = 0
    private var stream = 0
    private var buffering = true
    private var loudness = 0.0
    private var quietFrames = 0

    /** Whether the watch is sending audio. */
    @Volatile var connected = false
        private set

    /** Whether Skydive is listening. Audio waits here until it is. */
    @Volatile var open = false

    /** Starts a new stream and returns its ID. Audio from earlier streams is ignored from here on. */
    fun connect(): Int =
        synchronized(lock) {
            partialSize = 0
            connected = true
            ++stream
        }

    fun disconnect(id: Int) {
        synchronized(lock) { if (id == stream) connected = false }
    }

    fun clear() {
        synchronized(lock) {
            frames.clear()
            partialSize = 0
            quietFrames = 0
            buffering = true
        }
    }

    fun write(
        id: Int,
        bytes: ByteArray,
        count: Int,
    ) {
        synchronized(lock) {
            if (id != stream) return
            var offset = 0
            while (offset < count) {
                val size = minOf(count - offset, FRAME_BYTES - partialSize)
                bytes.copyInto(partial, partialSize, offset, offset + size)
                partialSize += size
                offset += size
                if (partialSize == FRAME_BYTES) {
                    if (frames.size == MAX_FRAMES) frames.removeFirst()
                    frames.addLast(partial)
                    partial = ByteArray(FRAME_BYTES)
                    partialSize = 0
                }
            }
        }
    }

    /** Fills [target] with the next 10 ms, or leaves it silent when nothing is ready. */
    fun read(
        target: ByteBuffer,
        count: Int,
    ) {
        if (!open || count != FRAME_BYTES) return
        val frame = synchronized(lock) { next() } ?: return
        target.put(frame)
    }

    private fun next(): ByteArray? {
        // Bluetooth delivers audio in bursts. Waiting for a few frames avoids gaps inside words.
        if (buffering && connected && frames.size < START_FRAMES) return null
        while (true) {
            val frame = frames.removeFirstOrNull()
            buffering = frame == null
            if (frame == null) return null
            quietFrames = if (isQuiet(frame)) quietFrames + 1 else 0
            // Skydive needs some silence to notice that a request has ended.
            if (quietFrames <= KEPT_QUIET_FRAMES || frames.size <= BEHIND_FRAMES) {
                loudness *= LOUDNESS_DECAY
                return frame
            }
        }
    }

    private fun isQuiet(frame: ByteArray): Boolean {
        var power = 0.0
        for (index in frame.indices step 2) {
            val sample = (frame[index].toInt() and 255) or (frame[index + 1].toInt() shl 8)
            power += sample.toDouble() * sample
        }
        val rms = sqrt(power / (frame.size / 2))
        loudness = maxOf(rms, loudness)
        return rms < maxOf(QUIET_RMS, loudness * QUIET_RATIO)
    }

    internal companion object {
        const val FRAME_BYTES = WatchLink.SAMPLE_RATE / 100 * 2
        const val START_FRAMES = 12
        const val BEHIND_FRAMES = 25
        const val KEPT_QUIET_FRAMES = 60
        private const val MAX_FRAMES = 3_000
        private const val QUIET_RMS = 120.0

        /** Background noise is quiet compared to recent speech, about 16 dB below it. */
        private const val QUIET_RATIO = 0.15

        // About 20% per second of audio played.
        private const val LOUDNESS_DECAY = 0.998
    }
}
