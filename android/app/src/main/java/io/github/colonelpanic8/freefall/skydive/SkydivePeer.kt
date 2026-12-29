package io.github.colonelpanic8.freefall.skydive

import android.os.Handler
import android.os.Looper
import io.github.colonelpanic8.freefall.data.AppLog
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.delay
import kotlinx.coroutines.suspendCancellableCoroutine
import kotlinx.coroutines.withTimeoutOrNull
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import org.webrtc.DataChannel
import org.webrtc.IceCandidate
import org.webrtc.MediaConstraints
import org.webrtc.MediaStream
import org.webrtc.MediaStreamTrack.MediaType
import org.webrtc.PeerConnection
import org.webrtc.PeerConnectionFactory
import org.webrtc.RTCStatsReport
import org.webrtc.RtpTransceiver
import org.webrtc.SdpObserver
import org.webrtc.SessionDescription
import org.webrtc.VideoFrame
import java.io.Closeable
import java.nio.ByteBuffer
import java.util.concurrent.atomic.AtomicBoolean
import kotlin.coroutines.resume
import kotlin.coroutines.resumeWithException

internal data class SkydiveMediaStats(
    val sentFrames: Long?,
    val sentAudioPackets: Long?,
    val hasAudioSignal: Boolean?,
) {
    fun problem(
        listening: Boolean,
        localSignal: Boolean,
    ): String? =
        when {
            sentFrames == 0L -> "No video sent"
            listening && sentAudioPackets == 0L -> "No audio sent"
            listening && !localSignal && hasAudioSignal == false -> "No microphone signal"
            else -> null
        }

    companion object {
        fun from(report: RTCStatsReport): SkydiveMediaStats {
            val items = report.statsMap.values

            fun count(
                kind: String,
                key: String,
            ) = items
                .filter { it.type == "outbound-rtp" && it.members["kind"] == kind }
                .mapNotNull { (it.members[key] as? Number)?.toLong() }
                .takeIf { it.isNotEmpty() }
                ?.sum()
            val energy =
                items.firstNotNullOfOrNull {
                    if (it.type == "media-source" && it.members["kind"] == "audio") it.members["totalAudioEnergy"] as? Number else null
                }
            return SkydiveMediaStats(count("video", "framesSent"), count("audio", "packetsSent"), energy?.let { it.toDouble() > 0 })
        }
    }
}

internal class IceGathering {
    private val firstCandidate = CompletableDeferred<Unit>()
    private val completedWithCandidates = CompletableDeferred<Boolean>()

    fun candidate() {
        firstCandidate.complete(Unit)
    }

    fun complete() {
        completedWithCandidates.complete(firstCandidate.isCompleted)
    }

    fun fail(error: Throwable) {
        completedWithCandidates.completeExceptionally(error)
        firstCandidate.completeExceptionally(error)
    }

    suspend fun await(): Boolean =
        withTimeoutOrNull(3_000L) {
            // Android can report COMPLETE before delivering the initial interfaces and never repeat it.
            if (!completedWithCandidates.await()) {
                firstCandidate.await()
                // Allow the remaining addresses to join the single, non-trickled offer.
                delay(150L)
            }
        } != null
}

internal class SkydivePeer(
    private val factory: PeerConnectionFactory,
) : Closeable {
    private val gathering = IceGathering()
    private val opened = CompletableDeferred<Unit>()
    private val created = CompletableDeferred<Unit>()
    private val closed = AtomicBoolean()
    private val handler = Handler(Looper.getMainLooper())
    private val disconnectTimeout = Runnable { if (!closed.get()) disconnected() }
    val events = Channel<String>(Channel.UNLIMITED)

    @Volatile var connected = false
        private set

    @Volatile var mediaStats: SkydiveMediaStats? = null
        private set

    fun sampleMedia() {
        if (connected && !closed.get()) {
            connection.getStats { report -> mediaStats = SkydiveMediaStats.from(report) }
        }
    }

    private val iceDisconnected = AtomicBoolean()
    private val pcDisconnected = AtomicBoolean()

    private fun disconnected(error: SkydiveFailure = SkydiveDisconnected()) {
        if (!closed.get()) AppLog.w(TAG, "Connection lost: ${error.message}")
        iceDisconnected.set(false)
        pcDisconnected.set(false)
        handler.removeCallbacks(disconnectTimeout)
        connected = false
        gathering.fail(error)
        opened.completeExceptionally(error)
        created.completeExceptionally(error)
        events.close(error)
    }

    private val observer =
        object : PeerConnection.Observer {
            override fun onSignalingChange(state: PeerConnection.SignalingState) = Unit

            override fun onIceConnectionChange(state: PeerConnection.IceConnectionState) {
                AppLog.i(TAG, "ICE state=$state")
                when (state) {
                    PeerConnection.IceConnectionState.FAILED, PeerConnection.IceConnectionState.CLOSED -> {
                        disconnected()
                    }

                    PeerConnection.IceConnectionState.DISCONNECTED -> {
                        iceDisconnected.set(true)
                        updateDisconnectTimer()
                    }

                    PeerConnection.IceConnectionState.CONNECTED, PeerConnection.IceConnectionState.COMPLETED -> {
                        iceDisconnected.set(false)
                        updateDisconnectTimer()
                    }

                    else -> {
                        return
                    }
                }
            }

            override fun onIceConnectionReceivingChange(receiving: Boolean) = Unit

            override fun onIceGatheringChange(state: PeerConnection.IceGatheringState) {
                if (state == PeerConnection.IceGatheringState.COMPLETE) gathering.complete()
            }

            override fun onIceCandidate(candidate: IceCandidate) {
                gathering.candidate()
            }

            override fun onIceCandidatesRemoved(candidates: Array<out IceCandidate>) = Unit

            override fun onAddStream(stream: MediaStream) = Unit

            override fun onRemoveStream(stream: MediaStream) = Unit

            override fun onDataChannel(channel: DataChannel) = Unit

            override fun onRenegotiationNeeded() = Unit

            override fun onConnectionChange(newState: PeerConnection.PeerConnectionState) {
                AppLog.i(TAG, "PeerConnection state=$newState")
                when (newState) {
                    PeerConnection.PeerConnectionState.FAILED, PeerConnection.PeerConnectionState.CLOSED -> {
                        disconnected()
                    }

                    PeerConnection.PeerConnectionState.DISCONNECTED -> {
                        pcDisconnected.set(true)
                        updateDisconnectTimer()
                    }

                    PeerConnection.PeerConnectionState.CONNECTED -> {
                        pcDisconnected.set(false)
                        updateDisconnectTimer()
                    }

                    else -> {
                        Unit
                    }
                }
            }
        }

    private fun updateDisconnectTimer() {
        if (closed.get()) return
        if (iceDisconnected.get() || pcDisconnected.get()) {
            handler.removeCallbacks(disconnectTimeout)
            handler.postDelayed(disconnectTimeout, DISCONNECT_GRACE_MS)
        } else {
            handler.removeCallbacks(disconnectTimeout)
        }
    }

    private val connection =
        factory.createPeerConnection(PeerConnection.RTCConfiguration(emptyList()), observer)
            ?: throw SkydiveFailure("Android could not create the Skydive WebRTC connection.")
    private val source = factory.createVideoSource(true)
    private val track = factory.createVideoTrack("freefall-screen", source)
    private val audioSource = factory.createAudioSource(MediaConstraints())
    private val audio = factory.createAudioTrack("freefall-audio", audioSource)

    @Volatile private var channel: DataChannel? = null

    suspend fun connect(
        signaler: SkydiveSignaler,
        goal: String,
        display: SkydiveDisplay,
        supportsPinch: Boolean,
        budget: StartupBudget,
    ) {
        connection.setAudioPlayout(false)
        listen(false)
        connection.addTransceiver(audio)
        val video =
            connection.addTransceiver(
                track,
                RtpTransceiver.RtpTransceiverInit(RtpTransceiver.RtpTransceiverDirection.SEND_ONLY),
            )
        val codecs =
            factory.getRtpSenderCapabilities(MediaType.MEDIA_TYPE_VIDEO).codecs.filter {
                it.name.equals("rtx", true) || (it.name.equals("H264", true) && it.parameters["packetization-mode"] == "1")
            }
        if (codecs.none { it.name.equals("H264", true) } || video.setCodecPreferences(codecs).isError) {
            throw SkydiveFailure("Freefall needs an H.264 screen encoder. WebRTC found none on this phone.")
        }
        val dc =
            connection.createDataChannel(
                "",
                DataChannel.Init().apply {
                    negotiated = true
                    ordered = true
                    id = 0
                },
            )
        channel = dc
        dc.registerObserver(
            object : DataChannel.Observer {
                override fun onBufferedAmountChange(previousAmount: Long) = Unit

                override fun onStateChange() {
                    if (closed.get()) return
                    when (dc.state()) {
                        DataChannel.State.OPEN -> {
                            connected = true
                            opened.complete(Unit)
                        }

                        DataChannel.State.CLOSING, DataChannel.State.CLOSED -> {
                            disconnected()
                        }

                        else -> {
                            return
                        }
                    }
                }

                override fun onMessage(buffer: DataChannel.Buffer) {
                    val bytes = ByteArray(buffer.data.remaining())
                    buffer.data.get(bytes)
                    val message = bytes.toString(Charsets.UTF_8)
                    if (!created.isCompleted) {
                        val event = runCatching { Json.parseToJsonElement(message) as? JsonObject }.getOrNull()
                        when ((event?.get("type") as? JsonPrimitive)?.content) {
                            "session.created" -> created.complete(Unit)
                            "error" -> disconnected(SkydiveFailure(formatStartupError(event)))
                            "session.closed" -> disconnected(SkydiveFailure(formatStartupClosed(event)))
                        }
                    }
                    events.trySend(message)
                }
            },
        )
        val sdp =
            budget.run("Preparing WebRTC", 5_000L) {
                val offer = createDescription { connection.createOffer(it, MediaConstraints()) }
                applyDescription { connection.setLocalDescription(it, offer) }
                val complete = gathering.await()
                if (opened.isCancelled) throw SkydiveDisconnected()
                val description = connection.localDescription?.description ?: throw SkydiveFailure("WebRTC did not produce a screen offer.")
                val count = description.lineSequence().count { it.startsWith("a=candidate:") }
                AppLog.i(TAG, "ICE gathering complete=$complete candidates=$count")
                if (count == 0) throw OfferNotSent()
                description
            }
        val answer =
            budget.run("Connecting to Skydive", 12_000L) {
                signaler.answer(sdp, goal, display, supportsPinch)
            }
        budget.run("Opening the secure connection", 9_000L) {
            MediaClock.process.anchor()
            applyDescription { connection.setRemoteDescription(it, SessionDescription(SessionDescription.Type.ANSWER, answer)) }
            opened.await()
            created.await()
        }
        AppLog.i(TAG, "WebRTC data channel opened and session.created received")
        source.capturerObserver.onCapturerStarted(true)
    }

    fun listen(enabled: Boolean) {
        if (!closed.get()) audio.setEnabled(enabled)
    }

    fun frame(frame: VideoFrame) {
        if (!closed.get()) source.capturerObserver.onFrameCaptured(frame)
    }

    fun send(text: String): Boolean {
        if (closed.get()) return false
        return channel?.send(DataChannel.Buffer(ByteBuffer.wrap(text.toByteArray()), false)) == true
    }

    override fun close() {
        if (!closed.compareAndSet(false, true)) return
        handler.removeCallbacks(disconnectTimeout)
        connected = false
        channel?.run {
            unregisterObserver()
            close()
            dispose()
        }
        events.close()
        source.capturerObserver.onCapturerStopped()
        connection.close()
        connection.dispose()
        track.dispose()
        source.dispose()
        audio.dispose()
        audioSource.dispose()
    }

    private companion object {
        const val TAG = "FreefallPeer"
        const val DISCONNECT_GRACE_MS = 8_000L
    }
}

internal fun formatStartupError(event: JsonObject): String {
    val error = event["error"] as? JsonObject ?: event

    fun field(key: String): String? =
        (error[key] as? JsonPrimitive)
            ?.takeIf { it.isString }
            ?.content
            ?.replace(Regex("[\\p{Cc}\\p{Cf}]"), " ")
            ?.replace(Regex("\\s+"), " ")
            ?.trim()
            ?.takeIf { it.isNotEmpty() }
            ?.let { if (it.length > 200) it.take(200) + "..." else it }

    val message = field("message")
    val code = field("code")
    val param = field("param")
    val summary = if (message != null) "Skydive: $message" else "Skydive rejected the session during startup."
    val extras = listOfNotNull(code, param?.let { "param=$it" })
    return if (extras.isEmpty()) summary else "$summary (${extras.joinToString(", ")})"
}

internal fun formatStartupClosed(event: JsonObject): String {
    val reason =
        (event["reason"] as? JsonPrimitive)
            ?.takeIf { it.isString }
            ?.content
            ?.replace(Regex("[\\p{Cc}\\p{Cf}]"), " ")
            ?.replace(Regex("\\s+"), " ")
            ?.trim()
            ?.takeIf { it.isNotEmpty() }
            ?.take(80)
    return if (reason != null) {
        "Skydive closed the session during startup ($reason)."
    } else {
        "Skydive closed the session during startup."
    }
}

private suspend fun createDescription(start: (SdpObserver) -> Unit): SessionDescription =
    suspendCancellableCoroutine { continuation ->
        start(
            object : SdpObserver {
                override fun onCreateSuccess(description: SessionDescription) {
                    continuation.resume(description)
                }

                override fun onSetSuccess() = Unit

                override fun onCreateFailure(error: String?) {
                    continuation.resumeWithException(IllegalStateException(error ?: "Offer creation failed."))
                }

                override fun onSetFailure(error: String?) = Unit
            },
        )
    }

private suspend fun applyDescription(start: (SdpObserver) -> Unit) {
    suspendCancellableCoroutine { continuation ->
        start(
            object : SdpObserver {
                override fun onCreateSuccess(description: SessionDescription) = Unit

                override fun onSetSuccess() {
                    continuation.resume(Unit)
                }

                override fun onCreateFailure(error: String?) = Unit

                override fun onSetFailure(error: String?) {
                    continuation.resumeWithException(IllegalStateException(error ?: "Session description was rejected."))
                }
            },
        )
    }
}
