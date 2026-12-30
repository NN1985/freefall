package io.github.colonelpanic8.freefall.assistant

import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioTrack
import android.os.Build
import android.os.Handler
import android.os.Looper
import io.github.colonelpanic8.freefall.SessionLifecycle
import io.github.colonelpanic8.freefall.SessionUiState
import io.github.colonelpanic8.freefall.data.AppLog
import kotlin.math.PI
import kotlin.math.abs
import kotlin.math.exp
import kotlin.math.min
import kotlin.math.sin

internal enum class AssistantCue { START, STOP }

/** Emits a start cue when a voice assistant session first becomes ready and a stop cue when it ends. */
internal class AssistantCueTracker {
    private var tracking = false
    private var started = false

    fun next(state: SessionUiState): AssistantCue? {
        if (state.active && state.assistantMode && !state.fromWatch) {
            if (!tracking) {
                tracking = true
                started = false
            }
            if (!started && state.lifecycle == SessionLifecycle.RUNNING) {
                started = true
                return AssistantCue.START
            }
            return null
        }
        if (tracking && !state.active) {
            tracking = false
            return AssistantCue.STOP
        }
        return null
    }
}

internal class AssistantCuePlayer {
    private val handler = Handler(Looper.getMainLooper())
    private val pcm = mutableMapOf<AssistantCue, ShortArray>()
    private val attributes =
        AudioAttributes
            .Builder()
            .setUsage(
                if (Build.VERSION.SDK_INT >= 26) AudioAttributes.USAGE_ASSISTANT else AudioAttributes.USAGE_ASSISTANCE_SONIFICATION,
            ).setContentType(AudioAttributes.CONTENT_TYPE_SONIFICATION)
            .build()

    fun play(cue: AssistantCue) {
        val samples = pcm.getOrPut(cue) { synthesize(cue) }
        val track =
            try {
                AudioTrack
                    .Builder()
                    .setAudioAttributes(attributes)
                    .setAudioFormat(
                        AudioFormat
                            .Builder()
                            .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                            .setSampleRate(SAMPLE_RATE)
                            .setChannelMask(AudioFormat.CHANNEL_OUT_MONO)
                            .build(),
                    ).setTransferMode(AudioTrack.MODE_STATIC)
                    .setBufferSizeInBytes(samples.size * 2)
                    .build()
            } catch (error: RuntimeException) {
                AppLog.w(TAG, "Could not create the $cue cue", error)
                return
            }
        try {
            track.write(samples, 0, samples.size)
            track.play()
        } catch (error: RuntimeException) {
            AppLog.w(TAG, "Could not play the $cue cue", error)
            track.release()
            return
        }
        handler.postDelayed({ track.release() }, samples.size * 1000L / SAMPLE_RATE + 250L)
    }

    private fun synthesize(cue: AssistantCue): ShortArray {
        val notes = if (cue == AssistantCue.START) listOf(LOW_HZ, HIGH_HZ) else listOf(HIGH_HZ, LOW_HZ)
        val noteSamples = SAMPLE_RATE * NOTE_MS / 1000
        val stride = SAMPLE_RATE * NOTE_STRIDE_MS / 1000
        val out = DoubleArray(stride * (notes.size - 1) + noteSamples)
        val attack = SAMPLE_RATE * 6 / 1000
        notes.forEachIndexed { index, hz ->
            val offset = index * stride
            for (i in 0 until noteSamples) {
                val t = i.toDouble() / SAMPLE_RATE
                val envelope = min(1.0, i.toDouble() / attack) * exp(-t * 18.0)
                out[offset + i] += envelope * (sin(2 * PI * hz * t) + 0.25 * sin(4 * PI * hz * t))
            }
        }
        val peak = out.maxOf { abs(it) }
        return ShortArray(out.size) { (out[it] / peak * AMPLITUDE * Short.MAX_VALUE).toInt().toShort() }
    }

    private companion object {
        const val TAG = "FreefallAssistantCue"
        const val SAMPLE_RATE = 48_000
        const val NOTE_MS = 220
        const val NOTE_STRIDE_MS = 90
        const val LOW_HZ = 659.25
        const val HIGH_HZ = 987.77
        const val AMPLITUDE = 0.32
    }
}
