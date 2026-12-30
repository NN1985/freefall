package io.github.colonelpanic8.freefall.wear

import android.content.Context
import android.media.AudioAttributes
import android.speech.tts.TextToSpeech
import android.speech.tts.UtteranceProgressListener
import android.util.Log
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.launch

/** Reads replies aloud on the watch or its headphones. */
internal class Speech(
    private val context: Context,
    private val scope: CoroutineScope,
) {
    /** Stays true briefly after the voice stops, so the microphone does not hear its echo. */
    val speaking = MutableStateFlow(false)
    private var engine: TextToSpeech? = null
    private var ready = false
    private var waiting: String? = null
    private var current = 0
    private var release: Job? = null

    /** Loading the engine takes a moment, so this runs before the first reply. */
    fun prepare() {
        if (engine != null) return
        engine =
            TextToSpeech(context) { status ->
                scope.launch {
                    ready = status == TextToSpeech.SUCCESS
                    if (ready) {
                        configure()
                        waiting?.let(::speak)
                    } else {
                        Log.w(TAG, "Text-to-speech is unavailable")
                        engine?.shutdown()
                        engine = null
                    }
                    waiting = null
                }
            }
    }

    fun speak(text: String) {
        if (!ready) {
            waiting = text
            prepare()
            return
        }
        val id = ++current
        speaking.value = true
        val started = engine?.speak(text, TextToSpeech.QUEUE_FLUSH, null, id.toString())
        // Some engines never report the end of an utterance.
        releaseAfter(id, if (started == TextToSpeech.SUCCESS) 5_000L + text.length * 150L else 0L)
    }

    fun stop() {
        waiting = null
        current++
        release?.cancel()
        engine?.stop()
        speaking.value = false
    }

    private fun configure() {
        engine?.setAudioAttributes(
            AudioAttributes
                .Builder()
                .setUsage(AudioAttributes.USAGE_ASSISTANT)
                .setContentType(AudioAttributes.CONTENT_TYPE_SPEECH)
                .build(),
        )
        engine?.setOnUtteranceProgressListener(
            object : UtteranceProgressListener() {
                override fun onStart(id: String?) = Unit

                override fun onDone(id: String?) {
                    scope.launch { id?.toIntOrNull()?.let { releaseAfter(it, ECHO_MILLIS) } }
                }

                @Deprecated("Deprecated in Java")
                override fun onError(id: String?) = onDone(id)

                override fun onError(
                    id: String?,
                    code: Int,
                ) = onDone(id)
            },
        )
    }

    private fun releaseAfter(
        id: Int,
        millis: Long,
    ) {
        if (id != current) return
        release?.cancel()
        release =
            scope.launch {
                delay(millis)
                if (id == current) speaking.value = false
            }
    }

    private companion object {
        const val TAG = "FreefallWatch"
        const val ECHO_MILLIS = 250L
    }
}
