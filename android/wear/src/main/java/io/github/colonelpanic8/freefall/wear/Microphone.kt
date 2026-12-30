package io.github.colonelpanic8.freefall.wear

import android.annotation.SuppressLint
import android.media.AudioFormat
import android.media.AudioRecord
import android.media.MediaRecorder
import io.github.colonelpanic8.freefall.watch.WatchLink
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.withContext
import java.io.IOException

/** Records until cancelled, passing [onAudio] 50 ms at a time. The caller holds the microphone permission. */
@SuppressLint("MissingPermission")
internal suspend fun recordMicrophone(onAudio: (ByteArray) -> Unit): Nothing =
    withContext(Dispatchers.IO) {
        val chunk = WatchLink.SAMPLE_RATE / 20 * 2
        val minimum =
            AudioRecord.getMinBufferSize(WatchLink.SAMPLE_RATE, AudioFormat.CHANNEL_IN_MONO, AudioFormat.ENCODING_PCM_16BIT)
        val recorder =
            AudioRecord(
                MediaRecorder.AudioSource.VOICE_RECOGNITION,
                WatchLink.SAMPLE_RATE,
                AudioFormat.CHANNEL_IN_MONO,
                AudioFormat.ENCODING_PCM_16BIT,
                maxOf(minimum, chunk * 4),
            )
        try {
            if (recorder.state != AudioRecord.STATE_INITIALIZED) throw IOException("The microphone could not start.")
            recorder.startRecording()
            while (true) {
                currentCoroutineContext().ensureActive()
                val bytes = ByteArray(chunk)
                val count = recorder.read(bytes, 0, bytes.size)
                if (count < 0) throw IOException("The microphone stopped with error $count.")
                if (count > 0) onAudio(if (count == bytes.size) bytes else bytes.copyOf(count))
            }
            @Suppress("UNREACHABLE_CODE")
            error("Recording only ends when cancelled")
        } finally {
            recorder.release()
        }
    }
