package io.github.colonelpanic8.freefall.wear

import android.content.Context
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.util.Log
import androidx.core.content.edit
import com.google.android.gms.wearable.CapabilityClient
import com.google.android.gms.wearable.Wearable
import io.github.colonelpanic8.freefall.watch.WatchCommand
import io.github.colonelpanic8.freefall.watch.WatchLink
import io.github.colonelpanic8.freefall.watch.WatchSession
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.channels.BufferOverflow
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlinx.coroutines.runInterruptible
import kotlinx.coroutines.tasks.await
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import java.io.IOException
import kotlin.math.sqrt

data class WatchUiState(
    val session: WatchSession = WatchSession(),
    /** The phone has been asked to start and has not answered yet. */
    val starting: Boolean = false,
    val listening: Boolean = false,
    /** A failure noticed on the watch itself. */
    val problem: String? = null,
    val spokenReplies: Boolean = true,
)

/** Talks to Freefall on the paired phone, which runs the session. */
class PhoneClient(
    private val app: Context,
) {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private val prefs = app.getSharedPreferences("freefall.watch", Context.MODE_PRIVATE)
    private val speech = Speech(app, scope)
    private val notifications = ReplyNotifications(app)
    private val mutable = MutableStateFlow(WatchUiState(spokenReplies = prefs.getBoolean(KEY_SPOKEN, true)))
    private val mutableFrame = MutableStateFlow<Bitmap?>(null)
    private val mutableLevels = MutableStateFlow(SILENCE)
    private var microphone: Job? = null
    private var startTimeout: Job? = null
    private var openActivities = 0
    private val visible get() = openActivities > 0

    val state: StateFlow<WatchUiState> = mutable.asStateFlow()
    val frame: StateFlow<Bitmap?> = mutableFrame.asStateFlow()
    val speaking: StateFlow<Boolean> = speech.speaking.asStateFlow()

    /** Recent microphone loudness from 0 to 1, newest first. */
    val levels: StateFlow<FloatArray> = mutableLevels.asStateFlow()

    fun activityStarted() {
        openActivities++
    }

    /** Android silences the microphone of an app that is not on screen. The session continues on the phone. */
    fun activityStopped() {
        openActivities--
        if (visible) return
        stopListening()
        speech.stop()
        mutableFrame.value = null
    }

    /** Catches up with the phone, or starts listening at once. */
    fun resume(listen: Boolean) {
        notifications.clear()
        if (state.value.spokenReplies) speech.prepare()
        if (listen) listen() else command(WatchCommand.Action.SYNC)
    }

    fun setSpokenReplies(enabled: Boolean) {
        prefs.edit { putBoolean(KEY_SPOKEN, enabled) }
        mutable.update { it.copy(spokenReplies = enabled) }
        if (enabled) speech.prepare() else speech.stop()
    }

    /** Starts a session, or resumes talking to the one already running. */
    fun listen() {
        val now = state.value
        if (microphone?.isActive == true || (now.session.active && !now.session.hearsWatch)) return
        speech.stop()
        mutable.update { it.copy(starting = !it.session.active, listening = true, problem = null) }
        microphone =
            scope.launch {
                try {
                    stream()
                } catch (error: CancellationException) {
                    throw error
                } catch (error: Exception) {
                    Log.w(TAG, "Streaming stopped", error)
                    fail(if (error is LinkProblem) error.message else "Lost the connection to your phone.")
                } finally {
                    mutable.update { it.copy(listening = false) }
                    mutableLevels.value = SILENCE
                }
            }
        startTimeout?.cancel()
        startTimeout =
            scope.launch {
                delay(START_TIMEOUT_MILLIS)
                if (state.value.starting) {
                    stopListening()
                    fail("Your phone did not answer. Check that Freefall is up to date on both devices.")
                }
            }
    }

    fun stopListening() {
        microphone?.cancel()
        microphone = null
    }

    fun interrupt() {
        speech.stop()
        if (state.value.session.canInterrupt) command(WatchCommand.Action.INTERRUPT)
    }

    fun end() {
        stopListening()
        speech.stop()
        startTimeout?.cancel()
        mutable.update { it.copy(starting = false) }
        command(WatchCommand.Action.END)
    }

    /** Asks for the phone's screen and waits for it to arrive. */
    suspend fun refreshFrame() {
        val before = frame.value
        command(WatchCommand.Action.FRAME)
        withTimeoutOrNull(FRAME_TIMEOUT_MILLIS) { frame.first { it !== before } }
    }

    fun receive(
        path: String,
        data: ByteArray,
    ) {
        when (path) {
            WatchLink.SESSION -> {
                val session = WatchLink.decode<WatchSession>(data)
                scope.launch {
                    if (session == null) fail("Update Freefall on your phone and watch.") else update(session)
                }
            }

            WatchLink.FRAME -> {
                scope.launch {
                    val image = withContext(Dispatchers.Default) { BitmapFactory.decodeByteArray(data, 0, data.size) }
                    if (visible && image != null) mutableFrame.value = image
                }
            }
        }
    }

    private fun update(session: WatchSession) {
        val before = state.value.session
        // An answer to an earlier SYNC can arrive after START was sent.
        if (state.value.starting && !session.active && session.problem == null) return
        startTimeout?.cancel()
        mutable.update { it.copy(session = session, starting = false, problem = null) }
        if (!session.active || !session.hearsWatch) stopListening()
        if (!session.hasScreen) mutableFrame.value = null
        val reply = session.reply
        if (reply != null && session.replyId > prefs.getLong(KEY_LAST_REPLY, 0L)) {
            prefs.edit { putLong(KEY_LAST_REPLY, session.replyId) }
            when {
                !visible -> notifications.show("Freefall", reply)
                state.value.spokenReplies -> speech.speak(reply)
            }
        }
        val problem = session.problem
        if (!visible && before.active && !session.active && problem != null) notifications.show("Freefall stopped", problem)
    }

    private fun fail(problem: String?) {
        startTimeout?.cancel()
        mutable.update { it.copy(starting = false, problem = problem) }
    }

    private fun command(action: WatchCommand.Action) {
        scope.launch {
            try {
                send(findPhone(), WatchCommand(action))
            } catch (error: CancellationException) {
                throw error
            } catch (error: Exception) {
                Log.w(TAG, "Could not send $action", error)
                fail(if (error is LinkProblem) error.message else "Lost the connection to your phone.")
            }
        }
    }

    /** Records from the first moment and sends the backlog once the phone is connected. */
    private suspend fun stream(): Unit =
        coroutineScope {
            val audio = Channel<ByteArray>(BACKLOG_CHUNKS, BufferOverflow.DROP_OLDEST)
            launch {
                try {
                    recordMicrophone {
                        mutableLevels.value = floatArrayOf(loudness(it), *mutableLevels.value.copyOf(DIAL_SIDE))
                        if (!speech.speaking.value) audio.trySend(it)
                    }
                } catch (error: IOException) {
                    throw LinkProblem(error.message ?: "The microphone could not start.")
                }
            }
            val phone = findPhone()
            send(phone, WatchCommand(WatchCommand.Action.START, spoken = state.value.spokenReplies))
            val channels = Wearable.getChannelClient(app)
            val channel = channels.openChannel(phone, WatchLink.AUDIO).await()
            try {
                val output = channels.getOutputStream(channel).await()
                withContext(Dispatchers.IO) {
                    for (chunk in audio) {
                        runInterruptible {
                            output.write(chunk)
                            output.flush()
                        }
                    }
                }
            } finally {
                withContext(NonCancellable) { runCatching { channels.close(channel).await() } }
            }
        }

    private suspend fun send(
        node: String,
        command: WatchCommand,
    ) {
        Wearable.getMessageClient(app).sendMessage(node, WatchLink.COMMAND, WatchLink.encode(command)).await()
    }

    private suspend fun findPhone(): String {
        val nodes =
            Wearable
                .getCapabilityClient(app)
                .getCapability(WatchLink.PHONE_CAPABILITY, CapabilityClient.FILTER_REACHABLE)
                .await()
                .nodes
        val phone = nodes.firstOrNull { it.isNearby } ?: nodes.firstOrNull()
        return phone?.id ?: throw LinkProblem("Can’t reach Freefall on your phone. Check that it is installed and connected.")
    }

    private fun loudness(pcm: ByteArray): Float {
        var power = 0.0
        for (index in pcm.indices step 2) {
            val sample = (pcm[index].toInt() and 255) or (pcm[index + 1].toInt() shl 8)
            power += sample.toDouble() * sample
        }
        return sqrt(sqrt(power / (pcm.size / 2)) / 4_000).toFloat().coerceAtMost(1f)
    }

    private class LinkProblem(
        message: String,
    ) : Exception(message)

    private companion object {
        val SILENCE = FloatArray(DIAL_SIDE + 1)
        const val TAG = "FreefallWatch"
        const val KEY_SPOKEN = "spoken_replies"
        const val KEY_LAST_REPLY = "last_reply"
        const val START_TIMEOUT_MILLIS = 12_000L
        const val FRAME_TIMEOUT_MILLIS = 3_000L

        /** 15 seconds at 50 ms each. */
        const val BACKLOG_CHUNKS = 300
    }
}
