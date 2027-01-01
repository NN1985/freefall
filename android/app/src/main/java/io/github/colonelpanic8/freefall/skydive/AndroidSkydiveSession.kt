package io.github.colonelpanic8.freefall.skydive

import android.app.KeyguardManager
import android.content.Context
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.graphics.Point
import android.hardware.display.DisplayManager
import android.media.AudioManager
import android.os.Build
import android.os.PowerManager
import android.os.SystemClock
import android.util.DisplayMetrics
import android.view.Display
import android.widget.Toast
import androidx.core.graphics.createBitmap
import io.github.colonelpanic8.freefall.assistant.HeadsetRequest
import io.github.colonelpanic8.freefall.control.CaptureRejected
import io.github.colonelpanic8.freefall.control.PortalCommand
import io.github.colonelpanic8.freefall.control.PortalCommandFailure
import io.github.colonelpanic8.freefall.control.ScreenPoint
import io.github.colonelpanic8.freefall.control.ScreenTransport
import io.github.colonelpanic8.freefall.control.ShizukuControlHost
import io.github.colonelpanic8.freefall.control.ShizukuUnavailableException
import io.github.colonelpanic8.freefall.data.AppLog
import io.github.colonelpanic8.freefall.data.FreefallSettings
import io.github.colonelpanic8.freefall.data.OverlayRestMode
import io.github.colonelpanic8.freefall.data.TtsMode
import io.github.colonelpanic8.freefall.skydive.overlay.FreefallHudOverlay
import io.github.colonelpanic8.freefall.skydive.overlay.HudActions
import io.github.colonelpanic8.freefall.skydive.overlay.HudTone
import io.github.colonelpanic8.freefall.skydive.overlay.SkydiveInkOverlay
import io.github.colonelpanic8.freefall.skydive.overlay.overlayPermissionGranted
import io.github.colonelpanic8.freefall.watch.WatchMicrophone
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.filterNotNull
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import org.webrtc.JavaI420Buffer
import org.webrtc.PeerConnectionFactory
import org.webrtc.VideoFrame
import org.webrtc.YuvHelper
import java.io.IOException
import java.nio.ByteBuffer
import kotlin.math.hypot

data class VirtualPreviewFrame(
    val bitmap: Bitmap,
    val screenWidth: Int,
    val screenHeight: Int,
)

internal class ScreenRoute(
    val name: String,
    val transport: ScreenTransport,
    val problem: suspend () -> String? = { null },
    val report: (String?) -> Unit = {},
    val capture: suspend () -> ScreenFrame = {
        val png = transport.screenshot()
        ScreenFrame.scaled(checkNotNull(BitmapFactory.decodeByteArray(png, 0, png.size)))
    },
    val supportsPinch: Boolean = false,
    /** Shows something other than the phone's own screen, so it keeps running while Freefall is open. */
    val detached: Boolean = false,
    val television: Boolean = false,
    val answer: (String) -> Unit = {},
    val prepare: suspend () -> Unit = {},
    val release: suspend () -> Unit = {},
)

internal class AndroidSkydiveSession(
    context: Context,
    private val factory: ScreenWebRtcFactory,
    private val signaler: SkydiveSignaling,
    private val budget: StartupBudget,
    private val routes: List<ScreenRoute>,
    private val settings: FreefallSettings,
    private val backgroundSince: StateFlow<Long?> = MutableStateFlow(0L),
    private val forceTts: Boolean = false,
    private val headset: HeadsetRequest? = null,
    /** Set when a watch started the session. It supplies the microphone and presents every reply. */
    private val watch: WatchMicrophone? = null,
    private val microphone: () -> String? = { "This session has no microphone." },
    private val unavailable: () -> String?,
    private val onOpenApp: (openSettings: Boolean) -> Unit = {},
    private val onEndRequested: () -> Unit = {},
    private val onMuteChanged: (Boolean) -> Unit = {},
    private val onMicrophoneIssue: (String?) -> Unit = {},
    private val onSpeakingChanged: (Boolean) -> Unit = {},
    private val onReply: (String) -> Unit = {},
    private val watchWantsPreview: () -> Boolean = { false },
    private val onPreviewFrame: (VirtualPreviewFrame?) -> Unit = {},
) : SkydiveSession {
    private val keyguard = checkNotNull(context.getSystemService(KeyguardManager::class.java))
    private val power = checkNotNull(context.getSystemService(PowerManager::class.java))
    private val app = context.applicationContext
    private val mainDisplay = checkNotNull(context.getSystemService(DisplayManager::class.java)?.getDisplay(Display.DEFAULT_DISPLAY))
    private val density = app.resources.displayMetrics.density

    private var inkOverlay: SkydiveInkOverlay? = null
    private var hudOverlay: FreefallHudOverlay? = null
    private var keepBannerOnClose = false

    @Volatile private var detail: ScreenDetail? = null
    private lateinit var route: ScreenRoute

    @Volatile override lateinit var display: SkydiveDisplay
        private set

    @Volatile private lateinit var peer: SkydivePeer

    @Volatile private var connecting = true
    private var announceListening = false
    private var serviceLabel: String? = null
    private var agentPhase = SessionPhase.CONNECTING
    private var lastActionLabel: String? = null
    private var activeTone = HudTone.LISTENING
    private val screenLevel = MicrophoneLevel()
    private val level = { screenLevel.level }
    private var listeningFactory: PeerConnectionFactory? = null
    private val audio = checkNotNull(app.getSystemService(AudioManager::class.java))
    private val inputs = Mutex()
    private val tts = FreefallTts(app, ::onTtsSpeakingChanged)

    @Volatile private var stopped = false

    @Volatile private var userMuted = false

    @Volatile private var ttsSpeaking = false

    @Volatile override var streamProblem: String? = null
        private set
    override val backend get() = route.name
    override val supportsPinch get() = ::route.isInitialized && route.supportsPinch
    override val television get() = routes.any { it.television }
    private val isDetached get() = ::route.isInitialized && route.detached
    private val detachedSince = SystemClock.uptimeMillis()

    @Volatile private var silent: String? = null
    override val microphoneProblem
        get() =
            when {
                userMuted -> "Microphone muted"
                else -> silent ?: microphone() ?: "The microphone could not start.".takeIf { screenLevel.failed }
            }
    override val events get() = peer.events

    @Volatile private var cursor: ScreenPoint? = null

    @Volatile private var frameFor: Long? = null

    @Volatile private var resizedAt = 0L

    /** Size of the phone's screen when the last frame was captured. */
    @Volatile private var frameScreen: Point? = null
    override val visibleSinceMillis: Long?
        get() {
            val since = if (isDetached) detachedSince else backgroundSince.value
            return since?.takeIf { it == frameFor }?.let { maxOf(it, resizedAt) }
        }
    override val pausedByUser get() = !isDetached && backgroundSince.value == null

    override fun captureMillis(ntpMillis: Long) = MediaClock.process.uptimeMillis(ntpMillis)

    override val overlayProblem: String?
        get() =
            when {
                television -> "drawings cannot be shown on the TV"
                isDetached -> "Freefall is running on a virtual display"
                backgroundSince.value == null -> "Freefall is open"
                !overlayPermissionGranted(app) -> "allow Freefall to display over other apps to see drawings"
                else -> null
            }

    @Volatile private var inputGeneration = 0L

    @Volatile private var sentGeneration = -1L
    override val frameAfterInput get() = sentGeneration == inputGeneration && inputGeneration % 2L == 0L

    private val hudActions =
        object : HudActions {
            override fun onToggleMute() = toggleMute()

            override fun onClearInk() {
                if (Build.VERSION.SDK_INT >= 26) inkOverlay?.clearMarks()
            }

            override fun onOpenApp() = onOpenApp(false)

            override fun onOpenSettings() = onOpenApp(true)

            override fun onEndSession() = onEndRequested()

            override fun onSetEffort(effort: String) = settings.setEffort(effort)

            override fun onSetTapFeedback(enabled: Boolean) = settings.setTapFeedback(enabled)

            override fun onSetShowInk(enabled: Boolean) {
                settings.setShowInk(enabled)
                if (Build.VERSION.SDK_INT >= 26) inkOverlay?.setMarksVisible(enabled)
            }

            override fun onSetRestMode(mode: OverlayRestMode) = settings.setRestMode(mode)

            override fun onBoundsChanged() {
                if (Build.VERSION.SDK_INT >= 26) inkOverlay?.refreshLayout()
            }
        }

    fun toggleMute() {
        if (stopped || silent != null) return
        userMuted = !userMuted
        syncMicrophone()
        onMuteChanged(microphoneProblem != null)
        if (!isDetached && Build.VERSION.SDK_INT >= 26 && backgroundSince.value != null) {
            updateHud(listening = microphoneProblem == null)
        }
    }

    override fun interrupt() {
        connecting = true
        tts.stop()
        syncMicrophone()
        watch?.clear()
    }

    fun deactivate() {
        if (stopped) return
        stopped = true
        tts.close()
        syncMicrophone()
    }

    private fun syncMicrophone() {
        if (!::peer.isInitialized || !peer.connected) {
            watch?.open = false
            return
        }
        val authorized = !connecting && !stopped && microphoneProblem == null && (isDetached || backgroundSince.value != null)
        val listening = authorized && !ttsSpeaking
        peer.listen(listening)
        watch?.open = listening
    }

    private fun onTtsSpeakingChanged(speaking: Boolean) {
        ttsSpeaking = speaking
        onSpeakingChanged(speaking)
        syncMicrophone()
    }

    private fun speakIfEnabled(text: String) {
        if (!connecting && !stopped && shouldSpeakReply()) tts.speak(text)
    }

    private fun shouldSpeakReply(): Boolean =
        when {
            watch != null -> false
            forceTts -> true
            settings.current.ttsMode == TtsMode.LOCKED -> keyguard.isKeyguardLocked || !power.isInteractive
            else -> settings.current.ttsMode == TtsMode.ALWAYS
        }

    private fun hideOverlays(keepBanner: Boolean = false) {
        if (Build.VERSION.SDK_INT >= 26) {
            inkOverlay?.close()
            if (!keepBanner) hudOverlay?.close()
        }
        inkOverlay = null
        if (!keepBanner) hudOverlay = null
        detail = null
        serviceLabel = null
    }

    private fun checkScreen(allowLocked: Boolean = isDetached) {
        if (stopped) throw SkydiveFailure("Freefall has stopped.")
        unavailable()?.let { throw SkydiveFailure(it) }
        if (!allowLocked && (keyguard.isKeyguardLocked || !power.isInteractive)) {
            throw SkydiveFailure("Unlock the phone before using Freefall.")
        }
    }

    override suspend fun connect(goal: String): SkydiveDisplay =
        withContext(Dispatchers.Default) {
            val anyDetached = routes.any { it.detached }
            checkScreen(allowLocked = anyDetached)
            budget.run("Starting screen control", 10_000L) { prepareScreen(anyDetached) }
            checkScreen()
            silent = microphone()
            if (goal.isBlank() || forceTts) silent?.let { throw SkydiveFailure(it) }
            if (silent == null) {
                listeningFactory =
                    if (watch != null) {
                        factory.createWatchFactory(screenLevel, watch)
                    } else {
                        factory.createListeningFactory(screenLevel, headset?.preferredInput(audio))
                    }
            }
            negotiate(goal)
        }

    override suspend fun reconnect(): SkydiveDisplay {
        hideOverlays()
        onMicrophoneIssue(null)
        frameFor = null
        sentGeneration = -1L
        cursor = null
        streamProblem = null
        microphoneIssue = null
        lastActionLabel = null
        activeTone = HudTone.LISTENING
        return withContext(Dispatchers.Default) {
            budget.run("Closing the previous connection", 4_000L) {
                peer.close()
            }
            checkScreen()
            screenLevel.reset()
            negotiate("")
        }
    }

    private suspend fun negotiate(goal: String): SkydiveDisplay {
        val rtcFactory = listeningFactory ?: factory.screenFactory
        try {
            StartupNetwork(app).use { network ->
                retryUnsentOffer {
                    val ready = budget.run("Waiting for the network", 6_000L) { network.awaitReady() }
                    checkScreen()
                    val candidate = SkydivePeer(rtcFactory)
                    peer = candidate
                    try {
                        val signaling =
                            SkydiveSignaler { offer, text, size, pinch ->
                                signaler.answerWhenReady(offer, text, size, pinch) {
                                    checkScreen()
                                    network.checkCurrent(ready)
                                }
                            }
                        candidate.connect(signaling, goal, display, route.supportsPinch, budget)
                    } catch (error: OfferNotSent) {
                        candidate.close()
                        throw error
                    }
                }
            }
        } catch (_: IOException) {
            throw SkydiveFailure("Could not reach Skydive. Check your network or VPN and try again.")
        }
        checkScreen()
        if (!peer.connected) throw SkydiveDisconnected()
        connecting = false
        if (silent == null && (goal.isBlank() || forceTts)) {
            budget.run("Starting the microphone", 3_000L) { awaitMicrophone() }
        }
        announceListening = goal.isBlank()
        return display
    }

    private suspend fun prepareScreen(detached: Boolean) {
        if (!detached) backgroundSince.filterNotNull().first()
        val (opened, size) =
            openFirstRoute(
                routes,
                detached,
                beforeMainScreen = {
                    checkScreen(allowLocked = false)
                    backgroundSince.filterNotNull().first()
                },
            )
        display = size
        route = opened
    }

    private suspend fun awaitMicrophone() {
        val before = screenLevel.sampleCount
        withContext(Dispatchers.Main.immediate) { syncMicrophone() }
        while (!userMuted && screenLevel.sampleCount == before) {
            microphoneProblem?.let { throw SkydiveFailure(it) }
            delay(20)
        }
        if (!userMuted) {
            recordingProblem()?.let { throw SkydiveFailure(it) }
            budget.mark("First microphone buffer received")
        }
    }

    private fun recordingProblem(): String? {
        if (watch != null) return null
        if (audio.isMicrophoneMute) return "Android has disabled microphone access."
        if (Build.VERSION.SDK_INT >= 29) {
            val captures =
                audio.activeRecordingConfigurations.filter {
                    it.clientAudioSource == LISTENING_AUDIO_SOURCE
                }
            if (captures.isNotEmpty() && captures.all { it.isClientSilenced }) return "Android is silencing Freefall's microphone."
        }
        return null
    }

    override suspend fun stream(): Unit =
        withContext(Dispatchers.Default) {
            val placeText = !isDetached && overlayPermissionGranted(app)
            var video = ScreenVideo(display, placeText)
            val pauses =
                if (isDetached) {
                    null
                } else {
                    launch(Dispatchers.Main.immediate) {
                        backgroundSince.collect { background ->
                            if (background == null) {
                                peer.listen(false)
                                frameFor = null
                                hideOverlays()
                            }
                        }
                    }
                }
            var missedFrame = false
            var lastPreviewAt = 0L
            var previewActive = false
            try {
                while (isActive) {
                    val background =
                        if (isDetached) {
                            detachedSince
                        } else {
                            backgroundSince.value ?: backgroundSince.filterNotNull().first()
                        }
                    val generation = inputGeneration
                    val started = SystemClock.elapsedRealtime()
                    checkScreen()
                    val screen = screenSize()
                    val frame =
                        try {
                            route.capture()
                        } catch (error: CancellationException) {
                            throw error
                        } catch (error: CaptureRejected) {
                            if (error.secure) throw SkydiveFailure("This app protects its screen from capture.")
                            if (missedFrame) throw SkydiveFailure("Portal refused two consecutive screen captures.")
                            missedFrame = true
                            frameFor = null
                            delay(400)
                            continue
                        } catch (error: ShizukuUnavailableException) {
                            val detail = error.message?.takeIf { it.isNotBlank() } ?: ShizukuControlHost.SERVER_STOPPED
                            route.report(detail)
                            throw SkydiveFailure(detail)
                        } catch (error: Exception) {
                            val detail = error.message?.takeIf { it.isNotBlank() } ?: "Screen capture failed."
                            route.report(detail)
                            throw SkydiveFailure("${route.name} stopped providing screen frames." + if (television) " $detail" else "")
                        }
                    missedFrame = false
                    if (screen != screenSize()) {
                        frame.close()
                        continue
                    }
                    frame.use {
                        currentCoroutineContext().ensureActive()
                        checkScreen()
                        if (it.display != display) {
                            resize(it.display)
                            video.close()
                            video = ScreenVideo(display, placeText)
                        }
                        val currentToken = if (isDetached) detachedSince else backgroundSince.value
                        if (currentToken == background && inputGeneration == generation && generation % 2L == 0L) {
                            val stamp = it.stamp
                            if (stamp != null && !stamp.fresh) {
                                if (System.nanoTime() - stamp.lastInputNanos > 4_000_000_000L) {
                                    throw SkydiveFailure("The virtual display did not update after input. Restart the session.")
                                }
                                return@use
                            }
                            detail = video.send(it.bitmap, cursor, peer)
                            sentGeneration = generation
                            frameScreen = screen
                            if (isDetached) {
                                val open = backgroundSince.value == null
                                if (open || watchWantsPreview()) {
                                    if (started - lastPreviewAt >= if (open) PREVIEW_INTERVAL_MS else WATCH_PREVIEW_INTERVAL_MS) {
                                        lastPreviewAt = started
                                        previewActive = true
                                        onPreviewFrame(VirtualPreviewFrame(video.snapshot(), display.screenWidth, display.screenHeight))
                                    }
                                } else if (previewActive) {
                                    previewActive = false
                                    onPreviewFrame(null)
                                }
                            }
                            updateStream(background, started)
                        }
                    }
                    val period =
                        when {
                            television -> 333L
                            backend == "portal" -> 400L
                            else -> 100L
                        }
                    delay(period - (SystemClock.elapsedRealtime() - started))
                }
            } finally {
                pauses?.cancel()
                if (previewActive) onPreviewFrame(null)
                video.close()
            }
        }

    private fun screenSize(): Point? {
        if (isDetached) return null
        val metrics = DisplayMetrics()
        @Suppress("DEPRECATION") // WindowMetrics needs API 30 and a window context.
        mainDisplay.getRealMetrics(metrics)
        return Point(metrics.widthPixels, metrics.heightPixels)
    }

    /** Refuses commands from here until [updateStream] sees a frame of the new size reach Skydive. */
    private suspend fun resize(size: SkydiveDisplay) {
        AppLog.i("FreefallSession", "Screen resized to ${size.screenWidth}x${size.screenHeight}, video ${size.width}x${size.height}")
        frameFor = null
        inputs.withLock {
            display = size
            cursor = null
            resizedAt = SystemClock.uptimeMillis()
        }
        withContext(Dispatchers.Main.immediate) {
            if (Build.VERSION.SDK_INT >= 26) inkOverlay?.close()
            inkOverlay = null
            detail = null
        }
    }

    override fun send(event: String) = peer.send(event)

    private var sampleAt = 0L
    private var warnAfter = 0L
    private var statsLoggedAt = 0L
    private var microphoneIssue: String? = null

    private suspend fun updateStream(
        background: Long,
        now: Long,
    ) {
        val resuming = frameFor != background
        val previousIssue = microphoneIssue
        if (resuming || now >= sampleAt) {
            sampleAt = now + 2_000
            peer.sampleMedia()
            microphoneIssue = microphoneProblem ?: if (!ttsSpeaking) recordingProblem() else null
        }
        val problem = microphoneIssue
        val changed = resuming || previousIssue != problem
        if (changed) warnAfter = now + 5_000
        val stats = peer.mediaStats?.takeIf { now >= warnAfter }
        val warning = stats?.problem(problem == null && watch == null, screenLevel.hasSignal)
        if (now >= statsLoggedAt + 30_000 && stats != null) {
            statsLoggedAt = now
            AppLog.d("FreefallSession", "Sent ${stats.sentFrames ?: 0} video frames and ${stats.sentAudioPackets ?: 0} audio packets")
        }
        if (!changed && streamProblem == warning) return
        (problem ?: warning)?.let { AppLog.w("FreefallSession", it) }
        withContext(Dispatchers.Main.immediate) {
            val currentToken = if (isDetached) detachedSince else backgroundSince.value
            if (currentToken != background) return@withContext
            frameFor = background
            streamProblem = warning
            syncMicrophone()
            onMuteChanged(microphoneProblem != null)
            onMicrophoneIssue(if (userMuted) null else problem ?: warning)
            val shown = if (isDetached) false else updateHud(listening = problem == null)
            if (announceListening && (!shown || problem != null) && !isDetached) {
                val cue = problem ?: "Freefall is listening. Read replies in Freefall or its notification."
                Toast.makeText(app, cue, Toast.LENGTH_LONG).show()
            }
            announceListening = false
        }
    }

    private fun ensureInkOverlay(): SkydiveInkOverlay? {
        if (Build.VERSION.SDK_INT < 26 || overlayProblem != null) return null
        val existing = inkOverlay
        if (existing != null) return existing
        return SkydiveInkOverlay(
            context = app,
            display = display,
            detail = { detail },
            occupiedBounds = { hudOverlay?.currentBounds() },
            onOpened = { hudOverlay?.bringToFront() },
        ).also {
            it.setMarksVisible(settings.current.showInk)
            inkOverlay = it
        }
    }

    private fun ensureHudOverlay(): FreefallHudOverlay? {
        if (Build.VERSION.SDK_INT < 26 || overlayProblem != null || !settings.current.floatingPill) return null
        return hudOverlay ?: FreefallHudOverlay(
            context = app,
            actions = hudActions,
            settings = { settings.current },
            loadPosition = settings::loadHudPosition,
            savePosition = settings::saveHudPosition,
        ).also { hudOverlay = it }
    }

    fun onPhaseChanged(phase: SessionPhase) {
        val previous = agentPhase
        agentPhase = phase
        if (previous.notice == phase.notice) return
        if (phase.notice != null) serviceLabel = null
        if (hudOverlay != null) updateHud(reveal = phase.notice != null)
    }

    private fun updateHud(
        listening: Boolean = microphoneProblem == null,
        tone: HudTone = if (streamProblem != null || !listening) HudTone.MUTED_OR_WARN else activeTone,
        statusOverride: String? = null,
        reveal: Boolean = false,
    ): Boolean {
        if (Build.VERSION.SDK_INT < 26) return false
        val hud = ensureHudOverlay() ?: return false
        val status =
            statusOverride
                ?: streamProblem
                ?: agentPhase.notice
                ?: serviceLabel
                ?: if (listening) "Listening" else "Mic off"
        return hud.show(
            status = status,
            tone = tone,
            micActive = listening,
            level = level.takeIf { listening },
            hasWarning = streamProblem != null || agentPhase == SessionPhase.SERVICE_ERROR,
            reveal = reveal,
            lastAction = lastActionLabel,
            detail = detail,
        )
    }

    override suspend fun showLabel(text: String?) {
        withContext(Dispatchers.Main.immediate) {
            if (overlayProblem != null) return@withContext
            checkScreen()
            serviceLabel = text
            updateHud()
        }
    }

    override suspend fun showReply(text: String?) {
        val clean = text?.trim()?.takeIf { it.isNotEmpty() } ?: return
        withContext(Dispatchers.Main.immediate) {
            onReply(clean)
            speakIfEnabled(clean)
            if (Build.VERSION.SDK_INT >= 26 && overlayProblem == null) {
                ensureHudOverlay()?.showReplyPeek(clean)
            }
        }
    }

    override suspend fun showAnswer(text: String) = route.answer(text)

    override suspend fun showStopReason(
        reason: String,
        isError: Boolean,
    ) {
        withContext(Dispatchers.Main.immediate) {
            if (isError) speakIfEnabled(reason)
            if (backgroundSince.value == null) return@withContext
            if (!isError && hudOverlay == null) return@withContext
            if (Build.VERSION.SDK_INT >= 26 && overlayPermissionGranted(app)) {
                inkOverlay?.close()
                inkOverlay = null
                val hud =
                    hudOverlay ?: FreefallHudOverlay(
                        context = app,
                        actions = hudActions,
                        settings = { settings.current },
                        loadPosition = settings::loadHudPosition,
                        savePosition = settings::saveHudPosition,
                    ).also { hudOverlay = it }
                keepBannerOnClose = hud.showStopBanner(if (isError) "Freefall stopped" else "Session ended", reason, isError)
            } else {
                Toast.makeText(app, reason, Toast.LENGTH_LONG).show()
            }
        }
    }

    override suspend fun showInput(visual: InputVisual) {
        withContext(Dispatchers.Main.immediate) {
            if (Build.VERSION.SDK_INT < 26 || overlayProblem != null) return@withContext
            if (visual is InputVisual.Swipe) {
                val distPx = hypot((visual.end.x - visual.start.x).toDouble(), (visual.end.y - visual.start.y).toDouble())
                if (distPx > 24.0 * density) {
                    inkOverlay?.fadeAndClearMarks()
                }
            } else if (visual is InputVisual.Pinch) {
                inkOverlay?.fadeAndClearMarks()
            }
            if (settings.current.tapFeedback) {
                ensureInkOverlay()?.showInput(visual)
            }
            activeTone = HudTone.ACTING
            lastActionLabel =
                when (visual) {
                    is InputVisual.Tap -> {
                        val verb = if (visual.longPress) "Long press" else "Tap"
                        "$verb (${visual.at.x}, ${visual.at.y})"
                    }

                    is InputVisual.Swipe -> {
                        "Swipe (${visual.start.x}, ${visual.start.y}) -> (${visual.end.x}, ${visual.end.y})"
                    }

                    is InputVisual.Pinch -> {
                        val verb = if (visual.zoomIn) "Zoom in" else "Zoom out"
                        val cx = (visual.startA.x + visual.startB.x) / 2
                        val cy = (visual.startA.y + visual.startB.y) / 2
                        "$verb ($cx, $cy)"
                    }
                }
            updateHud(
                tone = HudTone.ACTING,
                statusOverride =
                    when (visual) {
                        is InputVisual.Tap -> if (visual.longPress) "Long pressing" else "Tapping"
                        is InputVisual.Swipe -> "Swiping"
                        is InputVisual.Pinch -> if (visual.zoomIn) "Zooming in" else "Zooming out"
                    },
            )
            hudOverlay?.stepAsideFor(visual)
        }
    }

    override suspend fun draw(ink: SkydiveInk): String? =
        withContext(Dispatchers.Main.immediate) {
            if (ink == SkydiveInk.Clear) {
                if (Build.VERSION.SDK_INT >= 26) inkOverlay?.apply(ink)
                return@withContext null
            }
            overlayProblem?.let { return@withContext it }
            if (Build.VERSION.SDK_INT < 26) return@withContext "Freefall drawings require Android 8 or later"
            checkScreen()
            val layer = ensureInkOverlay() ?: return@withContext "Android refused the drawing overlay"
            if (layer.apply(ink)) null else "Android refused the drawing overlay"
        }

    override fun moveCursor(
        x: Int,
        y: Int,
    ) {
        cursor = ScreenPoint(x, y)
    }

    override suspend fun perform(
        command: PortalCommand,
        current: () -> Boolean,
    ): Boolean {
        checkScreen()
        if (!peer.connected) throw SkydiveDisconnected()
        if (command.method == "keyboard/input" || command.method == "keyboard/key") {
            withContext(Dispatchers.Main.immediate) {
                if (Build.VERSION.SDK_INT >= 26 && overlayProblem == null) {
                    activeTone = HudTone.ACTING
                    lastActionLabel = if (command.method == "keyboard/input") "Typing" else "Key press"
                    updateHud(tone = HudTone.ACTING, statusOverride = "Typing")
                }
            }
        }
        var refusal: String? = null
        try {
            return inputs.withLock {
                checkScreen()
                if (!current() || connecting || screenSize() != frameScreen) return@withLock false
                if (!peer.connected) throw SkydiveDisconnected()
                inputGeneration++
                try {
                    val canStillDispatch = {
                        !stopped &&
                            unavailable() == null &&
                            (isDetached || (!keyguard.isKeyguardLocked && power.isInteractive)) &&
                            current() &&
                            !connecting &&
                            peer.connected &&
                            screenSize() == frameScreen
                    }
                    route.transport.command(command, canRetry = canStillDispatch)
                } catch (error: ShizukuUnavailableException) {
                    val detail = error.message?.takeIf { it.isNotBlank() } ?: ShizukuControlHost.SERVER_STOPPED
                    route.report(detail)
                    throw SkydiveFailure(detail, inputUncertain = error.inputUncertain)
                } catch (error: PortalCommandFailure) {
                    if (isHarmlessRefusal(command.method, television, error)) {
                        if (command.method == "keyboard/input") refusal = error.detail
                        throw SkydiveRejected(error.detail)
                    }
                    val message = formatScreenControlFailure(route.name, error)
                    if (error.recoverable) route.report(message)
                    throw SkydiveFailure(message, inputUncertain = error.dispatched)
                } catch (error: IOException) {
                    val raw = error.message?.trim()?.takeIf { it.isNotEmpty() }
                    val detail =
                        if (raw != null) {
                            "${route.name} lost contact during input ($raw). Check the screen before retrying."
                        } else {
                            "${route.name} stopped responding during input. Check the screen before retrying."
                        }
                    route.report(detail)
                    throw SkydiveFailure(detail, inputUncertain = true)
                } finally {
                    inputGeneration++
                }
            }
        } finally {
            withContext(Dispatchers.Main.immediate) {
                activeTone = HudTone.LISTENING
                if (Build.VERSION.SDK_INT >= 26 && overlayProblem == null) {
                    val listening = refusal == null && microphoneProblem == null && streamProblem == null
                    updateHud(
                        tone = if (listening) HudTone.LISTENING else HudTone.MUTED_OR_WARN,
                        statusOverride = refusal?.let { "Couldn't type: $it" },
                    )
                }
            }
        }
    }

    override suspend fun close() {
        onPreviewFrame(null)
        withContext(Dispatchers.Main.immediate) {
            deactivate()
            hideOverlays(keepBanner = keepBannerOnClose)
        }
        if (::route.isInitialized) {
            try {
                route.release()
            } catch (error: Exception) {
                AppLog.w("FreefallSession", "Could not release screen control", error)
            }
        }
        withContext(Dispatchers.IO) {
            try {
                if (::peer.isInitialized) peer.close()
            } finally {
                listeningFactory?.dispose()
            }
        }
    }

    private companion object {
        const val PREVIEW_INTERVAL_MS = 140L
        const val WATCH_PREVIEW_INTERVAL_MS = 400L
    }
}

/** Nothing reached the device and screen control still works, so only this command fails. */
internal fun isHarmlessRefusal(
    method: String,
    television: Boolean,
    error: PortalCommandFailure,
): Boolean = !error.dispatched && (television || (method == "keyboard/input" && !error.recoverable))

internal fun formatScreenControlFailure(
    routeName: String,
    error: PortalCommandFailure,
): String {
    val detail = error.detail.trim().ifBlank { "unknown error" }
    val isShizuku = routeName == "shizuku" || routeName == "shizuku-virtual"
    return when {
        isShizuku && error.dispatched -> {
            "Screen control could not finish the gesture ($detail). Check the screen, and restart Shizuku if taps keep failing."
        }

        !isShizuku && error.dispatched -> {
            "Screen control reported an error ($detail). Check the screen before retrying."
        }

        !error.recoverable -> {
            "Screen control refused the command: $detail."
        }

        isShizuku && error.repaired -> {
            "Screen control failed ($detail) even after restarting Freefall's Shizuku helper. Open Shizuku and restart it, then try again."
        }

        isShizuku -> {
            "Screen control failed ($detail). Try restarting Freefall's Shizuku helper or restarting Shizuku."
        }

        else -> {
            "Screen control refused the command ($detail). Check $routeName and try again."
        }
    }
}

private class ScreenVideo(
    private val display: SkydiveDisplay,
    private val placeText: Boolean,
) {
    private val image = createBitmap(display.width, display.height)
    private val canvas = Canvas(image)
    private val rgba = ByteBuffer.allocateDirect(image.byteCount)
    private val paint = Paint(Paint.ANTI_ALIAS_FLAG).apply { style = Paint.Style.STROKE }

    fun send(
        bitmap: Bitmap,
        pointer: ScreenPoint?,
        peer: SkydivePeer,
    ): ScreenDetail? {
        canvas.drawBitmap(bitmap, null, android.graphics.Rect(0, 0, image.width, image.height), null)
        pointer?.let {
            paint.color = Color.BLACK
            paint.strokeWidth = 4f
            canvas.drawCircle(it.x.toFloat(), it.y.toFloat(), 7f, paint)
            paint.color = Color.WHITE
            paint.strokeWidth = 2f
            canvas.drawCircle(it.x.toFloat(), it.y.toFloat(), 7f, paint)
        }
        rgba.clear()
        image.copyPixelsToBuffer(rgba)
        rgba.rewind()
        val buffer = JavaI420Buffer.allocate(image.width, image.height)
        val frame = VideoFrame(buffer, 0, System.nanoTime())
        try {
            YuvHelper.ABGRToI420(
                rgba,
                image.rowBytes,
                buffer.dataY,
                buffer.strideY,
                buffer.dataU,
                buffer.strideU,
                buffer.dataV,
                buffer.strideV,
                image.width,
                image.height,
            )
            peer.frame(frame)
            return if (placeText) ScreenDetail(display, buffer.dataY, buffer.strideY) else null
        } finally {
            frame.release()
        }
    }

    fun snapshot(): Bitmap = checkNotNull(image.copy(Bitmap.Config.ARGB_8888, false))

    fun close() = image.recycle()
}
