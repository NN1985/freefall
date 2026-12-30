package io.github.colonelpanic8.freefall.skydive

import android.content.Context
import android.media.AudioDeviceInfo
import android.media.AudioFormat
import android.media.MediaRecorder
import io.github.colonelpanic8.freefall.watch.WatchLink
import io.github.colonelpanic8.freefall.watch.WatchMicrophone
import org.webrtc.PeerConnectionFactory
import org.webrtc.ScreenEncoderFactory
import org.webrtc.audio.JavaAudioDeviceModule
import java.nio.ByteBuffer
import java.util.concurrent.locks.LockSupport

internal const val LISTENING_AUDIO_SOURCE = MediaRecorder.AudioSource.VOICE_RECOGNITION

/** Lazily owns native WebRTC PeerConnectionFactories for screen-only and listening sessions. */
class ScreenWebRtcFactory(
    context: Context,
) {
    private val appContext = context.applicationContext

    private val initialized by lazy {
        PeerConnectionFactory.initialize(
            PeerConnectionFactory.InitializationOptions
                .builder(appContext)
                .createInitializationOptions(),
        )
    }

    internal val screenFactory: PeerConnectionFactory by lazy {
        createFactory(sampleRate = 48_000, muted = true) { _, _ -> }
    }

    /** Hears the watch and never opens this phone's microphone, which Android withholds from a locked phone. */
    internal fun createWatchFactory(
        level: MicrophoneLevel,
        microphone: WatchMicrophone,
    ): PeerConnectionFactory =
        createFactory(WatchLink.SAMPLE_RATE, muted = false) { buffer, bytes ->
            buffer.position(0)
            microphone.read(buffer, bytes)
            buffer.position(0)
            level.observePcm16(buffer, bytes)
        }

    /** WebRTC hands [fill] a silent 10 ms buffer in place of recorded audio. */
    private fun createFactory(
        sampleRate: Int,
        muted: Boolean,
        fill: (ByteBuffer, Int) -> Unit,
    ): PeerConnectionFactory {
        initialized
        var nextBuffer = 0L
        val supplied =
            JavaAudioDeviceModule
                .builder(appContext)
                .setSampleRate(sampleRate)
                .setAudioSource(LISTENING_AUDIO_SOURCE)
                .setUseHardwareAcousticEchoCanceler(false)
                .setUseHardwareNoiseSuppressor(false)
                .setEnableVolumeLogger(false)
                .setAudioBufferCallback { buffer, _, _, _, _, _ ->
                    val now = System.nanoTime()
                    nextBuffer = maxOf(now, nextBuffer + 10_000_000L)
                    LockSupport.parkNanos(nextBuffer - now)
                    fill(buffer, buffer.capacity())
                    nextBuffer
                }.createAudioDeviceModule()
        supplied.setAudioRecordEnabled(false)
        supplied.setMicrophoneMute(muted)
        supplied.setSpeakerMute(true)
        return try {
            PeerConnectionFactory
                .builder()
                .setAudioDeviceModule(supplied)
                .setVideoEncoderFactory(ScreenEncoderFactory())
                .createPeerConnectionFactory()
        } finally {
            supplied.release()
        }
    }

    internal fun createListeningFactory(
        screenLevel: MicrophoneLevel,
        preferredInput: AudioDeviceInfo?,
    ): PeerConnectionFactory {
        initialized
        val microphone =
            JavaAudioDeviceModule
                .builder(appContext)
                .setInputSampleRate(48_000)
                .setAudioSource(LISTENING_AUDIO_SOURCE)
                .setEnableVolumeLogger(false)
                .setAudioBufferCallback { buffer, format, _, _, bytes, timestamp ->
                    if (format == AudioFormat.ENCODING_PCM_16BIT) screenLevel.observePcm16(buffer, bytes)
                    timestamp
                }.setUseHardwareAcousticEchoCanceler(false)
                .setUseHardwareNoiseSuppressor(true)
                .setAudioRecordErrorCallback(
                    object : JavaAudioDeviceModule.AudioRecordErrorCallback {
                        override fun onWebRtcAudioRecordInitError(message: String?) {
                            screenLevel.failed = true
                        }

                        override fun onWebRtcAudioRecordStartError(
                            code: JavaAudioDeviceModule.AudioRecordStartErrorCode?,
                            message: String?,
                        ) {
                            screenLevel.failed = true
                        }

                        override fun onWebRtcAudioRecordError(message: String?) {
                            screenLevel.failed = true
                        }
                    },
                ).setAudioRecordStateCallback(
                    object : JavaAudioDeviceModule.AudioRecordStateCallback {
                        override fun onWebRtcAudioRecordStart() {
                            screenLevel.reset()
                            screenLevel.failed = false
                        }

                        override fun onWebRtcAudioRecordStop() = screenLevel.reset()
                    },
                ).createAudioDeviceModule()
        microphone.setSpeakerMute(true)
        return try {
            preferredInput?.let(microphone::setPreferredInputDevice)
            PeerConnectionFactory
                .builder()
                .setAudioDeviceModule(microphone)
                .setVideoEncoderFactory(ScreenEncoderFactory())
                .createPeerConnectionFactory()
        } finally {
            microphone.release()
        }
    }
}
