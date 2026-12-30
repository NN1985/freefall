package io.github.colonelpanic8.freefall.watch

import android.content.Context
import android.graphics.Bitmap
import android.os.PowerManager
import androidx.core.graphics.scale
import com.google.android.gms.wearable.ChannelClient
import com.google.android.gms.wearable.Wearable
import io.github.colonelpanic8.freefall.AssistantLaunchResult
import io.github.colonelpanic8.freefall.FreefallController
import io.github.colonelpanic8.freefall.WatchRequest
import io.github.colonelpanic8.freefall.data.AppLog
import io.github.colonelpanic8.freefall.skydive.VirtualPreviewFrame
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.conflate
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.transformWhile
import kotlinx.coroutines.launch
import kotlinx.coroutines.runInterruptible
import kotlinx.coroutines.tasks.await
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import java.io.ByteArrayOutputStream

/** Runs sessions for a paired watch and keeps the watch informed until they end. */
class WatchCompanion(
    private val app: Context,
    private val controller: FreefallController,
) {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private val microphone = WatchMicrophone()
    private val streaming = MutableStateFlow(false)
    private var updates: Job? = null
    private var idle: Job? = null
    private var lastFrame: VirtualPreviewFrame? = null

    fun onCommand(
        node: String,
        data: ByteArray,
    ) {
        val command =
            WatchLink.decode<WatchCommand>(data) ?: run {
                AppLog.w(TAG, "Ignored a command from an incompatible watch app")
                return
            }
        scope.launch {
            when (command.action) {
                WatchCommand.Action.SYNC -> follow(node)
                WatchCommand.Action.START -> start(node, command.spoken)
                WatchCommand.Action.INTERRUPT -> controller.interruptCurrentOutput()
                WatchCommand.Action.END -> controller.endSession()
                WatchCommand.Action.FRAME -> sendFrame(node)
            }
        }
    }

    fun onAudio(channel: ChannelClient.Channel) {
        val stream = microphone.connect()
        streaming.value = true
        scope.launch(Dispatchers.IO) {
            try {
                Wearable.getChannelClient(app).getInputStream(channel).await().use { input ->
                    val bytes = ByteArray(WatchMicrophone.FRAME_BYTES * 10)
                    while (true) {
                        val count = runInterruptible { input.read(bytes) }
                        if (count < 0) break
                        microphone.write(stream, bytes, count)
                    }
                }
            } catch (error: CancellationException) {
                throw error
            } catch (error: Exception) {
                AppLog.i(TAG, "Watch audio stopped: ${error.javaClass.simpleName}")
            } finally {
                microphone.disconnect(stream)
                streaming.value = microphone.connected
            }
        }
    }

    private fun start(
        node: String,
        spoken: Boolean,
    ) {
        // The message only keeps a sleeping phone awake until this returns. The session then holds its own wake lock.
        app
            .getSystemService(PowerManager::class.java)
            ?.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "freefall:watch_start")
            ?.acquire(START_WAKE_MILLIS)
        if (!controller.isSessionActive() && !microphone.connected) microphone.clear()
        when (val result = controller.startFromWatch(WatchRequest(microphone, spoken))) {
            is AssistantLaunchResult.NeedsSetup -> {
                AppLog.i(TAG, "Watch request refused: ${result.reason}")
                follow(node, result.reason)
            }

            else -> {
                follow(node)
                endWhenAbandoned()
            }
        }
    }

    /** Sends every change to [node] until the session ends, or the current state once when there is none. */
    private fun follow(
        node: String,
        setup: String? = null,
    ) {
        updates?.cancel()
        updates =
            scope.launch {
                controller.sessionState
                    .transformWhile {
                        emit(it.toWatchSession(setup))
                        it.active
                    }.distinctUntilChanged()
                    .conflate()
                    .collect { session ->
                        send(node, WatchLink.SESSION, WatchLink.encode(session))
                        delay(UPDATE_INTERVAL_MILLIS)
                    }
            }
    }

    /** A session costs quota and battery, so one nobody is talking to does not stay open. */
    private fun endWhenAbandoned() {
        if (idle?.isActive == true) return
        idle =
            scope.launch {
                while (controller.sessionState.value.let { it.active && it.fromWatch }) {
                    val state = combine(controller.sessionState, streaming, ::Pair)
                    val before = state.first()
                    val changed = withTimeoutOrNull(ABANDONED_MILLIS) { state.first { it != before } }
                    val (session, listening) = before
                    if (changed == null && !listening && session.toWatchSession().phase == WatchSession.Phase.LISTENING) {
                        AppLog.i(TAG, "Ending the watch session after ${ABANDONED_MILLIS / 1000} idle seconds")
                        controller.endSession()
                        break
                    }
                }
            }
    }

    private suspend fun sendFrame(node: String) {
        controller.previewForWatch(PREVIEW_MILLIS)
        val frame =
            withTimeoutOrNull(FRAME_TIMEOUT_MILLIS) {
                controller.virtualPreview.first { it != null && it !== lastFrame }
            } ?: return
        lastFrame = frame
        val jpeg = withContext(Dispatchers.Default) { compress(frame.bitmap) } ?: return
        send(node, WatchLink.FRAME, jpeg)
    }

    private fun compress(bitmap: Bitmap): ByteArray? {
        val width = minOf(FRAME_WIDTH, bitmap.width)
        val scaled = bitmap.scale(width, (bitmap.height * width / bitmap.width).coerceAtLeast(1))
        for (quality in intArrayOf(60, 40, 20)) {
            val output = ByteArrayOutputStream()
            scaled.compress(Bitmap.CompressFormat.JPEG, quality, output)
            if (output.size() <= WatchLink.MAX_FRAME_BYTES) return output.toByteArray()
        }
        return null
    }

    private suspend fun send(
        node: String,
        path: String,
        data: ByteArray,
    ) {
        try {
            Wearable.getMessageClient(app).sendMessage(node, path, data).await()
        } catch (error: CancellationException) {
            throw error
        } catch (error: Exception) {
            AppLog.d(TAG, "Watch did not receive $path: ${error.javaClass.simpleName}")
        }
    }

    private companion object {
        const val TAG = "FreefallWatch"
        const val START_WAKE_MILLIS = 15_000L
        const val UPDATE_INTERVAL_MILLIS = 150L
        const val ABANDONED_MILLIS = 120_000L
        const val PREVIEW_MILLIS = 5_000L
        const val FRAME_TIMEOUT_MILLIS = 2_500L

        /** About as wide as a watch screen in pixels. */
        const val FRAME_WIDTH = 450
    }
}
