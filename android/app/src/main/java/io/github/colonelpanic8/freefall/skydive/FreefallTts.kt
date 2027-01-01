package io.github.colonelpanic8.freefall.skydive

import android.content.Context
import android.media.AudioAttributes
import android.media.AudioFocusRequest
import android.media.AudioManager
import android.os.Build
import android.speech.tts.TextToSpeech
import android.speech.tts.UtteranceProgressListener
import androidx.annotation.MainThread
import androidx.annotation.RequiresApi
import io.github.colonelpanic8.freefall.data.AppLog
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.launch

/** Holds at most one active audio-focus grant and releases it cleanly when speech ends. */
internal class AudioFocusLease(
    private val acquireFocus: () -> (() -> Unit)?,
) {
    private var releaseFocus: (() -> Unit)? = null
    val held get() = releaseFocus != null

    fun acquire() {
        if (releaseFocus != null) return
        releaseFocus = acquireFocus()
    }

    fun release() {
        val action = releaseFocus ?: return
        releaseFocus = null
        action()
    }
}

internal class FreefallTts(
    context: Context,
    onSpeakingChanged: (Boolean) -> Unit = {},
) {
    private val app = context.applicationContext
    private val audio = app.getSystemService(AudioManager::class.java)
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main)
    private var engine: TextToSpeech? = null
    private var ready = false
    private var closed = false
    private var latest: String? = null
    private val focus = AudioFocusLease(::requestAudioFocus)
    private val playback =
        SpeechPlayback(scope, { withEngine { stop() } }) { speaking ->
            if (speaking) focus.acquire() else focus.release()
            onSpeakingChanged(speaking)
        }
    private val activeId get() = playback.activeId
    private val attributes: AudioAttributes =
        AudioAttributes
            .Builder()
            .setUsage(if (Build.VERSION.SDK_INT >= 26) AudioAttributes.USAGE_ASSISTANT else AudioAttributes.USAGE_MEDIA)
            .setContentType(AudioAttributes.CONTENT_TYPE_SPEECH)
            .build()

    @MainThread
    fun speak(rawText: String) {
        val text = rawText.replace(Regex("\\s+"), " ").trim()
        if (closed || text.isEmpty() || (latest == text && activeId != null)) return
        latest = text
        if (ready) {
            play(text)
        } else if (engine == null) {
            engine =
                runCatching {
                    TextToSpeech(app) { status -> scope.launch { initialize(status) } }
                }.onFailure { AppLog.w(TAG, "TTS initialization failed", it) }.getOrNull()
        }
    }

    @MainThread
    fun stop() {
        latest = null
        playback.stop()
    }

    @MainThread
    fun close() {
        if (closed) return
        closed = true
        stop()
        focus.release()
        scope.cancel()
        withEngine { shutdown() }
        engine = null
    }

    private fun requestAudioFocus(): (() -> Unit)? {
        val manager = audio ?: return null
        return runCatching {
            if (Build.VERSION.SDK_INT >= 26) {
                requestAudioFocusO(manager)
            } else {
                @Suppress("DEPRECATION")
                val granted =
                    manager.requestAudioFocus(
                        null,
                        AudioManager.STREAM_MUSIC,
                        AudioManager.AUDIOFOCUS_GAIN_TRANSIENT_MAY_DUCK,
                    ) == AudioManager.AUDIOFOCUS_REQUEST_GRANTED
                if (granted) {
                    {
                        @Suppress("DEPRECATION")
                        try {
                            manager.abandonAudioFocus(null)
                        } catch (error: RuntimeException) {
                            AppLog.w(TAG, "Could not release audio focus", error)
                        }
                        Unit
                    }
                } else {
                    null
                }
            }
        }.onFailure { AppLog.w(TAG, "Audio focus request failed", it) }.getOrNull()
    }

    @RequiresApi(26)
    private fun requestAudioFocusO(manager: AudioManager): (() -> Unit)? {
        val request =
            AudioFocusRequest
                .Builder(AudioManager.AUDIOFOCUS_GAIN_TRANSIENT_MAY_DUCK)
                .setAudioAttributes(attributes)
                .setOnAudioFocusChangeListener {}
                .build()
        if (manager.requestAudioFocus(request) != AudioManager.AUDIOFOCUS_REQUEST_GRANTED) return null
        return {
            try {
                manager.abandonAudioFocusRequest(request)
            } catch (error: RuntimeException) {
                AppLog.w(TAG, "Could not release audio focus", error)
            }
        }
    }

    private fun withEngine(action: TextToSpeech.() -> Unit) {
        try {
            engine?.action()
        } catch (error: RuntimeException) {
            AppLog.w(TAG, "TTS engine unavailable", error)
        }
    }

    private fun initialize(status: Int) {
        val current = engine ?: return
        if (status != TextToSpeech.SUCCESS || current.setAudioAttributes(attributes) != TextToSpeech.SUCCESS) {
            AppLog.w(TAG, "TTS unavailable")
            withEngine { shutdown() }
            engine = null
            latest = null
            return
        }
        current.setOnUtteranceProgressListener(
            object : UtteranceProgressListener() {
                override fun onStart(utteranceId: String?) = Unit

                override fun onDone(utteranceId: String?) {
                    scope.launch { playback.finished(utteranceId) }
                }

                @Deprecated("Deprecated in Java")
                override fun onError(utteranceId: String?) = onDone(utteranceId)

                override fun onError(
                    utteranceId: String?,
                    errorCode: Int,
                ) = onDone(utteranceId)

                override fun onStop(
                    utteranceId: String?,
                    interrupted: Boolean,
                ) = onDone(utteranceId)
            },
        )
        ready = true
        latest?.let(::play)
    }

    private fun play(text: String) {
        playback.start(text.length) { id ->
            runCatching { engine?.speak(text, TextToSpeech.QUEUE_FLUSH, null, id) == TextToSpeech.SUCCESS }
                .getOrDefault(false)
        }
    }

    private companion object {
        const val TAG = "FreefallTts"
    }
}
