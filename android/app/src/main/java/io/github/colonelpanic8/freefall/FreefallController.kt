package io.github.colonelpanic8.freefall

import android.Manifest
import android.app.KeyguardManager
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.os.Build
import android.os.PowerManager
import android.os.SystemClock
import android.widget.Toast
import androidx.core.content.ContextCompat
import io.github.colonelpanic8.freefall.assistant.AssistantCuePlayer
import io.github.colonelpanic8.freefall.assistant.AssistantCueTracker
import io.github.colonelpanic8.freefall.assistant.HeadsetRequest
import io.github.colonelpanic8.freefall.auth.ChatGptAccount
import io.github.colonelpanic8.freefall.auth.ChatGptAccountStore
import io.github.colonelpanic8.freefall.auth.ChatGptSignIn
import io.github.colonelpanic8.freefall.auth.SignInState
import io.github.colonelpanic8.freefall.auth.SubscriptionAccess
import io.github.colonelpanic8.freefall.control.PortalClient
import io.github.colonelpanic8.freefall.control.PortalCommand
import io.github.colonelpanic8.freefall.control.PortalIdentity
import io.github.colonelpanic8.freefall.control.ScreenControlStatus
import io.github.colonelpanic8.freefall.control.ScreenPoint
import io.github.colonelpanic8.freefall.control.ScreenPrimitives
import io.github.colonelpanic8.freefall.control.ScreenRouteStatus
import io.github.colonelpanic8.freefall.control.ShizukuControlHost
import io.github.colonelpanic8.freefall.control.ShizukuRouteTracker
import io.github.colonelpanic8.freefall.data.AppLog
import io.github.colonelpanic8.freefall.data.FreefallSettings
import io.github.colonelpanic8.freefall.data.TtsMode
import io.github.colonelpanic8.freefall.notifications.FreefallNotificationListener
import io.github.colonelpanic8.freefall.service.FreefallService
import io.github.colonelpanic8.freefall.service.NotificationSnapshot
import io.github.colonelpanic8.freefall.service.ServiceCoverage
import io.github.colonelpanic8.freefall.skydive.AndroidSkydiveSession
import io.github.colonelpanic8.freefall.skydive.PhoneActionStep
import io.github.colonelpanic8.freefall.skydive.ScreenRoute
import io.github.colonelpanic8.freefall.skydive.ScreenWebRtcFactory
import io.github.colonelpanic8.freefall.skydive.SessionOutcome
import io.github.colonelpanic8.freefall.skydive.SessionPhase
import io.github.colonelpanic8.freefall.skydive.SessionResult
import io.github.colonelpanic8.freefall.skydive.SkydiveAgent
import io.github.colonelpanic8.freefall.skydive.SkydiveFailure
import io.github.colonelpanic8.freefall.skydive.SkydiveSignaling
import io.github.colonelpanic8.freefall.skydive.StartupBudget
import io.github.colonelpanic8.freefall.skydive.VirtualPreviewFrame
import io.github.colonelpanic8.freefall.skydive.overlay.overlayPermissionGranted
import io.github.colonelpanic8.freefall.tv.LgTvControl
import io.github.colonelpanic8.freefall.tv.LgTvDiscovery
import io.github.colonelpanic8.freefall.tv.LgTvSetup
import io.github.colonelpanic8.freefall.tv.LgTvStore
import io.github.colonelpanic8.freefall.tv.PairedTv
import io.github.colonelpanic8.freefall.tv.SsapClient
import io.github.colonelpanic8.freefall.watch.WatchMicrophone
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import okhttp3.OkHttpClient
import java.io.IOException
import java.net.DatagramSocket

enum class SessionMode {
    SCREEN_SHARE,
    VOICE_ASSISTANT,
}

internal data class SessionProfile(
    val mode: SessionMode,
    val virtualDisplay: Boolean,
    val forceLiveMic: Boolean,
    val forceTts: Boolean,
    val headset: HeadsetRequest? = null,
    val tv: PairedTv? = null,
    val watch: WatchRequest? = null,
) {
    /** Shares something other than the phone's own screen, so Freefall can stay open or the phone can lock. */
    val detached get() = virtualDisplay || tv != null
}

/** A session started from the watch, which supplies the microphone and presents the replies. */
internal class WatchRequest(
    val microphone: WatchMicrophone,
    /** Whether the watch reads replies aloud. */
    val spoken: Boolean,
)

sealed interface AssistantLaunchResult {
    data class Started(
        val virtualDisplay: Boolean,
        val assistantMode: Boolean = false,
    ) : AssistantLaunchResult

    data object AlreadyActive : AssistantLaunchResult

    data class NeedsSetup(
        val reason: String,
    ) : AssistantLaunchResult
}

enum class SessionLifecycle { IDLE, STARTING, RUNNING, STOPPING }

data class SessionUiState(
    val lifecycle: SessionLifecycle = SessionLifecycle.IDLE,
    val virtualDisplay: Boolean = false,
    val assistantMode: Boolean = false,
    val fromWatch: Boolean = false,
    val tvName: String? = null,
    val phase: SessionPhase = SessionPhase.CONNECTING,
    val statusLine: String = "",
    val latestReply: String? = null,
    /** When [latestReply] arrived, in epoch milliseconds. A repeated reply gets a new time. */
    val repliedAt: Long = 0L,
    val steps: List<PhoneActionStep> = emptyList(),
    val effects: Int = 0,
    val micMuted: Boolean = false,
    val speaking: Boolean = false,
    val lastResult: SessionResult? = null,
    val errorBanner: String? = null,
    val micIssue: String? = null,
) {
    val detached get() = virtualDisplay || tvName != null
    val active get() = lifecycle == SessionLifecycle.STARTING || lifecycle == SessionLifecycle.RUNNING
    val canInterrupt get() =
        lifecycle == SessionLifecycle.RUNNING &&
            (speaking || phase == SessionPhase.ACTING || phase == SessionPhase.THINKING)
}

private class SessionAttempt(
    val profile: SessionProfile,
    host: ShizukuControlHost?,
    allowSharedWake: Boolean,
) {
    val id = SystemClock.elapsedRealtimeNanos()
    val display = if (profile.virtualDisplay) host?.VirtualControl(id, allowSharedWake) else null
    var agent: SkydiveAgent? = null
    var session: AndroidSkydiveSession? = null
    var muted = false
    var releaseHeadset: (() -> Unit)? = null
    val followUps = mutableListOf<String>()
    lateinit var job: Job

    fun clearHeadsetRoute() {
        val release = releaseHeadset ?: return
        releaseHeadset = null
        release()
    }
}

class FreefallController(
    private val app: Context,
    val settings: FreefallSettings,
    val accountStore: ChatGptAccountStore,
    val tvStore: LgTvStore,
    val shizukuHost: ShizukuControlHost?,
    private val webRtcFactory: ScreenWebRtcFactory,
    val backgroundSince: StateFlow<Long?>,
) {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private val portalHttp by lazy { OkHttpClient() }
    private val portalIdentity by lazy { PortalIdentity(app) }
    private val signInHelper = ChatGptSignIn(save = accountStore::save)
    private var signInJob: Job? = null

    val tvSetup =
        LgTvSetup(
            scope = scope,
            store = tvStore,
            search = { LgTvDiscovery(prepare = ::useLocalNetwork).search() },
            pair = { tv, onWaiting ->
                val client = SsapClient(tv.address, clientKey = null, certSha256 = null)
                try {
                    client.pair(tv, onWaiting)
                } finally {
                    withContext(NonCancellable + Dispatchers.IO) { client.close() }
                }
            },
            onPaired = { settings.setTvTarget(it.id) },
        )

    private val mutableSession = MutableStateFlow(SessionUiState())
    val sessionState: StateFlow<SessionUiState> = mutableSession.asStateFlow()

    private val mutableScreenControl = MutableStateFlow(ScreenControlStatus())
    val screenControl: StateFlow<ScreenControlStatus> = mutableScreenControl.asStateFlow()

    private val mutableVirtualPreview = MutableStateFlow<VirtualPreviewFrame?>(null)
    val virtualPreview: StateFlow<VirtualPreviewFrame?> = mutableVirtualPreview.asStateFlow()

    val account: StateFlow<ChatGptAccount?> = accountStore.account
    val signInState: StateFlow<SignInState> = signInHelper.state
    val selectedTv: PairedTv? get() = tvStore.find(settings.current.tvTarget)
    val virtualDisplaySupported: Boolean get() = shizukuHost != null && Build.VERSION.SDK_INT >= 33

    @Volatile private var current: SessionAttempt? = null
    private var lastAttemptId = 0L

    @Volatile private var watchPreviewUntil = 0L
    private val activeProfile get() = current?.profile
    private val keyguard = checkNotNull(app.getSystemService(KeyguardManager::class.java))
    private val power = checkNotNull(app.getSystemService(PowerManager::class.java))
    private val routeTracker = ShizukuRouteTracker()
    private var virtualDisplayStatus: String? = null
    private var refreshJob: Job? = null

    init {
        shizukuHost?.setOnAccessChanged(::refreshScreenControl)
        val cues = AssistantCueTracker()
        val player = AssistantCuePlayer()
        scope.launch { mutableSession.collect { state -> cues.next(state)?.let(player::play) } }
    }

    fun refreshScreenControl() {
        refreshJob?.cancel()
        refreshJob =
            scope.launch {
                val access = shizukuHost?.accessStatus()
                val recovered = routeTracker.onAccessUpdated(access)
                if (recovered && mutableSession.value.errorBanner?.let(ShizukuControlHost::startsWithAccessStatusMessage) == true) {
                    mutableSession.value = mutableSession.value.copy(errorBanner = null)
                }
                val routes =
                    settings.current.backends.map { id ->
                        if (id == "portal") {
                            probePortalRoute()
                        } else {
                            probeShizukuRoute(access)
                        }
                    }
                mutableScreenControl.value = ScreenControlStatus(routes, access, virtualDisplayStatus)
            }
    }

    fun startSignIn() {
        if (signInJob?.isActive == true) return
        signInJob = scope.launch { signInHelper.run() }
    }

    fun cancelSignIn() {
        signInJob?.cancel()
        signInJob = null
        signInHelper.reset()
    }

    fun forgetTv(id: String) {
        if (activeProfile?.tv?.id == id) endSession()
        if (settings.current.tvTarget == id) settings.setTvTarget(null)
        tvStore.forget(id)
    }

    fun signOut() {
        cancelSignIn()
        endSession()
        accountStore.clear()
    }

    fun requestShizukuAccess() {
        val host = shizukuHost ?: return
        scope.launch {
            val result = host.requestAccess()
            if (result == ShizukuControlHost.ALLOWED) {
                routeTracker.clearShizuku()
                mutableSession.value = mutableSession.value.copy(errorBanner = null)
            } else {
                if (host.accessStatus() == ShizukuControlHost.ALLOWED) {
                    routeTracker.report("shizuku", result)
                }
                mutableSession.value = mutableSession.value.copy(errorBanner = result)
                Toast.makeText(app, result, Toast.LENGTH_LONG).show()
                if (result == ShizukuControlHost.SERVER_STOPPED) {
                    host.openShizukuApp()
                }
            }
            refreshScreenControl()
        }
    }

    fun openShizukuApp() {
        val host = shizukuHost ?: return
        if (!host.openShizukuApp()) {
            mutableSession.value = mutableSession.value.copy(errorBanner = ShizukuControlHost.NOT_INSTALLED)
            Toast.makeText(app, ShizukuControlHost.NOT_INSTALLED, Toast.LENGTH_LONG).show()
        }
    }

    fun restartShizukuHelper() {
        val host = shizukuHost ?: return
        scope.launch {
            val outcome = runCatching { host.restartHelper() }
            if (outcome.isSuccess) {
                routeTracker.clearShizuku()
                mutableSession.value = mutableSession.value.copy(errorBanner = null)
                Toast.makeText(app, "Shizuku helper restarted.", Toast.LENGTH_SHORT).show()
            } else {
                val message = outcome.exceptionOrNull()?.message ?: ShizukuControlHost.SERVER_STOPPED
                if (host.accessStatus() == ShizukuControlHost.ALLOWED) {
                    routeTracker.report("shizuku", message)
                } else {
                    routeTracker.clearShizuku()
                }
                mutableSession.value = mutableSession.value.copy(errorBanner = message)
                Toast.makeText(app, message, Toast.LENGTH_LONG).show()
                if (message == ShizukuControlHost.SERVER_STOPPED) {
                    host.openShizukuApp()
                }
            }
            refreshScreenControl()
        }
    }

    fun clearErrorBanner() {
        mutableSession.value = mutableSession.value.copy(errorBanner = null)
    }

    fun startOrFollowUp(
        prompt: String?,
        returnToSharedApp: () -> Unit,
    ) {
        val clean = prompt?.trim().orEmpty()
        if (followUp(clean, returnToSharedApp)) return
        val tv = selectedTv
        val profile =
            SessionProfile(
                mode = SessionMode.SCREEN_SHARE,
                virtualDisplay = tv == null && settings.current.virtualDisplay && virtualDisplaySupported,
                forceLiveMic = false,
                forceTts = false,
                tv = tv,
            )
        startSession(clean, profile, returnToSharedApp)
    }

    fun startVoiceAssistant(
        prompt: String? = null,
        returnToSharedApp: () -> Unit = {},
    ) {
        val clean = prompt?.trim().orEmpty()
        if (followUp(clean, returnToSharedApp)) return
        if (!virtualDisplaySupported) {
            mutableSession.value = SessionUiState(errorBanner = "Voice assistant requires Android 13 or later with Shizuku.")
            return
        }
        val profile =
            SessionProfile(
                mode = SessionMode.VOICE_ASSISTANT,
                virtualDisplay = virtualDisplaySupported,
                forceLiveMic = true,
                forceTts = true,
            )
        startSession(clean, profile, returnToSharedApp)
    }

    private fun followUp(
        text: String,
        returnToSharedApp: () -> Unit,
    ): Boolean {
        val attempt = current ?: return false
        if (!mutableSession.value.active) return false
        if (text.isNotBlank()) {
            attempt.agent?.sendFollowUp(text) ?: attempt.followUps.add(text)
        }
        if (!attempt.profile.detached) returnToSharedApp()
        return true
    }

    private fun owns(attempt: SessionAttempt) = current === attempt && mutableSession.value.active

    private fun startSession(
        cleanPrompt: String,
        profile: SessionProfile,
        returnToSharedApp: () -> Unit,
    ) {
        if (!accountStore.signedIn) {
            mutableSession.value = mutableSession.value.copy(errorBanner = "Sign in to ChatGPT before starting Freefall.")
            return
        }
        val assistantMode = profile.mode == SessionMode.VOICE_ASSISTANT
        val micWanted = profile.watch == null && (profile.forceLiveMic || settings.current.liveMic)
        if (profile.virtualDisplay && !lockedOperationAllowed()) {
            mutableSession.value = SessionUiState(errorBanner = LOCKED_SETUP)
            return
        }
        val attempt = SessionAttempt(profile, shizukuHost, settings.current.allowLockedAssistant)
        current = attempt
        lastAttemptId = attempt.id
        AppLog.i(
            TAG,
            "Session ${attempt.id} starting: mode=${profile.mode} virtual=${profile.virtualDisplay} tv=${profile.tv != null} " +
                "watch=${profile.watch != null} routes=${settings.current.backends} effort=${settings.current.effort} mic=$micWanted",
        )
        mutableSession.value =
            SessionUiState(
                lifecycle = SessionLifecycle.STARTING,
                virtualDisplay = profile.virtualDisplay,
                assistantMode = assistantMode,
                fromWatch = profile.watch != null,
                tvName = profile.tv?.name,
                statusLine = "Starting Freefall…",
                micMuted = profile.watch == null && (!micWanted || !hasMicPermission()),
            )
        attempt.job =
            scope.launch(start = CoroutineStart.LAZY) {
                val budget =
                    StartupBudget(SystemClock::elapsedRealtime, { stage, elapsed ->
                        AppLog.i(TAG, "Session ${attempt.id} +${elapsed}ms $stage")
                        scope.launch {
                            if (owns(attempt) && mutableSession.value.lifecycle == SessionLifecycle.STARTING) {
                                mutableSession.value = mutableSession.value.copy(statusLine = "$stage…")
                            }
                        }
                    })

                fun startupWatchdog() =
                    scope.launch {
                        delay(budget.remainingMillis)
                        if (owns(attempt) && mutableSession.value.lifecycle == SessionLifecycle.STARTING) {
                            stopAttempt(attempt, budget.failure().message)
                        }
                    }
                var watchdog = startupWatchdog()
                try {
                    val binding = budget.run("Starting the background service", 5_000L) { FreefallService.ensureStarted(app, attempt.id) }
                    if (binding.coverage == ServiceCoverage.NONE) {
                        throw SkydiveFailure(
                            if (profile.watch == null) {
                                "Android did not allow Freefall to run in the background."
                            } else {
                                "Android blocked Freefall from starting in the background. On your phone, allow Unrestricted battery in " +
                                    "Freefall’s Voice assistant settings."
                            },
                        )
                    }
                    if (profile.watch == null && !binding.microphone && (cleanPrompt.isBlank() || profile.forceLiveMic)) {
                        throw SkydiveFailure("Android did not allow microphone access. Open Freefall and check the microphone permission.")
                    }
                    if (!owns(attempt)) return@launch
                    attempt.releaseHeadset = profile.headset?.select(app)
                    val session = createSession(attempt, budget)
                    val agent = SkydiveAgent(session, log = { level, message -> AppLog.add(level, "FreefallAgent", message) })
                    attempt.session = session
                    attempt.agent = agent
                    if (attempt.muted) session.toggleMute()
                    attempt.followUps.forEach(agent::sendFollowUp)
                    attempt.followUps.clear()
                    if (!profile.detached) returnToSharedApp()
                    val result =
                        agent.run(cleanPrompt) { progress ->
                            if (owns(attempt)) {
                                session.onPhaseChanged(progress.phase)
                                val starting = progress.phase == SessionPhase.CONNECTING
                                if (starting && mutableSession.value.lifecycle == SessionLifecycle.RUNNING) {
                                    budget.restart()
                                    watchdog = startupWatchdog()
                                } else if (!starting) {
                                    watchdog.cancel()
                                }
                                mutableSession.value =
                                    mutableSession.value.copy(
                                        lifecycle = if (starting) SessionLifecycle.STARTING else SessionLifecycle.RUNNING,
                                        phase = progress.phase,
                                        statusLine = progress.statusLine,
                                        latestReply = progress.latestReply,
                                        steps = progress.steps,
                                        effects = progress.effects,
                                    )
                            }
                        }
                    AppLog.i(
                        TAG,
                        "Session ${attempt.id} finished outcome=${result.outcome} effects=${result.effects} refused=${result.refusals}: ${result.summary}",
                    )
                    if (current === attempt && mutableSession.value.errorBanner == null) {
                        mutableSession.value =
                            SessionUiState(
                                fromWatch = profile.watch != null,
                                latestReply = result.latestReply ?: mutableSession.value.latestReply,
                                repliedAt = mutableSession.value.repliedAt,
                                steps = result.steps,
                                effects = result.effects,
                                lastResult = result,
                                errorBanner =
                                    result.summary.takeIf {
                                        result.outcome == SessionOutcome.FAILED || result.outcome == SessionOutcome.UNKNOWN
                                    },
                            )
                    }
                } catch (error: CancellationException) {
                    throw error
                } catch (error: Exception) {
                    AppLog.w(
                        TAG,
                        "Startup failed during ${budget.stage}: ${(error as? SkydiveFailure)?.message ?: error.javaClass.simpleName}",
                    )
                    if (owns(attempt)) {
                        mutableSession.value =
                            SessionUiState(
                                fromWatch = profile.watch != null,
                                errorBanner = (error as? SkydiveFailure)?.message ?: "Freefall could not start. Try again.",
                            )
                    }
                } finally {
                    watchdog.cancel()
                    attempt.clearHeadsetRoute()
                    if (current === attempt) {
                        current = null
                        mutableSession.value = mutableSession.value.copy(lifecycle = SessionLifecycle.IDLE, speaking = false)
                        mutableVirtualPreview.value = null
                        FreefallService.stop(app, attempt.id)
                        refreshScreenControl()
                    }
                }
            }
        attempt.job.start()
    }

    private fun stopAttempt(
        attempt: SessionAttempt,
        reason: String? = null,
    ) {
        if (!owns(attempt)) return
        AppLog.i(TAG, "Session ${attempt.id} stopping: ${reason ?: "ended by you"}")
        mutableSession.value = mutableSession.value.copy(lifecycle = SessionLifecycle.STOPPING, errorBanner = reason, speaking = false)
        mutableVirtualPreview.value = null
        attempt.agent?.cancel() ?: attempt.job.cancel()
        attempt.session?.deactivate()
        attempt.clearHeadsetRoute()
        FreefallService.stop(app, attempt.id)
    }

    fun endSession() {
        current?.let { stopAttempt(it) }
    }

    fun toggleMute() {
        val attempt = current ?: return
        if (!owns(attempt)) return
        val session = attempt.session
        if (session == null) {
            attempt.muted = !attempt.muted
            mutableSession.value = mutableSession.value.copy(micMuted = attempt.muted)
        } else {
            session.toggleMute()
        }
    }

    fun interruptCurrentOutput() {
        val attempt = current ?: return
        if (!owns(attempt) || mutableSession.value.lifecycle == SessionLifecycle.STARTING) return
        attempt.agent?.interruptCurrentWork()
    }

    private fun lockedOperationAllowed(): Boolean = settings.current.allowLockedAssistant || !isLocked()

    private fun isLocked() = keyguard.isKeyguardLocked || keyguard.isDeviceLocked || !power.isInteractive

    fun isSessionDisplay(displayId: Int): Boolean = current?.display?.displayId == displayId

    internal fun allowsVirtualPanel(displayId: Int): Boolean =
        displayId > 0 && mutableSession.value.active && isSessionDisplay(displayId) && lockedOperationAllowed()

    internal fun onVirtualAppsReady(displayId: Int) {
        if (allowsVirtualPanel(displayId)) current?.display?.onAppsReady(displayId)
    }

    internal fun startFromAssistant(
        fromKeyguard: Boolean,
        headset: HeadsetRequest?,
    ): AssistantLaunchResult {
        if ((fromKeyguard || isLocked()) && !settings.current.allowLockedAssistant) return AssistantLaunchResult.NeedsSetup(LOCKED_SETUP)
        if (mutableSession.value.active) return AssistantLaunchResult.AlreadyActive
        if (!accountStore.signedIn) {
            return AssistantLaunchResult.NeedsSetup("Open Freefall to sign in to ChatGPT.")
        }
        val handsFree = settings.current.assistantHandsFree
        if (handsFree && !virtualDisplaySupported) {
            return AssistantLaunchResult.NeedsSetup("Voice assistant requires Android 13 or later with Shizuku.")
        }
        if (!handsFree && !settings.current.liveMic) {
            return AssistantLaunchResult.NeedsSetup("Turn on Live microphone in Freefall to use voice assistant.")
        }
        if (!hasMicPermission()) {
            return AssistantLaunchResult.NeedsSetup("Open Freefall to allow microphone access.")
        }
        val useVirtual =
            if (handsFree) {
                virtualDisplaySupported
            } else {
                settings.current.virtualDisplay && virtualDisplaySupported
            }
        if ((fromKeyguard || isLocked()) && !useVirtual) {
            val detail =
                if (!virtualDisplaySupported) {
                    "Locked assistant mode requires Android 13 or later with Shizuku."
                } else {
                    "Enable Voice assistant mode or Virtual display in Freefall settings to use Freefall while locked."
                }
            return AssistantLaunchResult.NeedsSetup(detail)
        }
        val profile =
            SessionProfile(
                mode = if (handsFree) SessionMode.VOICE_ASSISTANT else SessionMode.SCREEN_SHARE,
                virtualDisplay = useVirtual,
                forceLiveMic = handsFree,
                forceTts = handsFree,
                headset = headset,
            )
        startSession(cleanPrompt = "", profile = profile, returnToSharedApp = {})
        return AssistantLaunchResult.Started(virtualDisplay = useVirtual, assistantMode = handsFree)
    }

    /** Always uses a virtual display, so the phone can stay locked in a pocket. */
    internal fun startFromWatch(request: WatchRequest): AssistantLaunchResult {
        if (mutableSession.value.active) return AssistantLaunchResult.AlreadyActive
        if (!accountStore.signedIn) return AssistantLaunchResult.NeedsSetup("Open Freefall on your phone to sign in to ChatGPT.")
        if (!virtualDisplaySupported) {
            return AssistantLaunchResult.NeedsSetup("Using Freefall from a watch requires a phone with Android 13 or later and Shizuku.")
        }
        if (!lockedOperationAllowed()) return AssistantLaunchResult.NeedsSetup(LOCKED_SETUP)
        val profile =
            SessionProfile(
                mode = SessionMode.VOICE_ASSISTANT,
                virtualDisplay = true,
                forceLiveMic = false,
                forceTts = false,
                watch = request,
            )
        startSession(cleanPrompt = "", profile = profile, returnToSharedApp = {})
        return AssistantLaunchResult.Started(virtualDisplay = true, assistantMode = true)
    }

    fun sendVirtualTap(
        normX: Float,
        normY: Float,
    ) {
        val frame = mutableVirtualPreview.value ?: return
        val x = (normX.coerceIn(0f, 1f) * (frame.screenWidth - 1)).toInt()
        val y = (normY.coerceIn(0f, 1f) * (frame.screenHeight - 1)).toInt()
        sendPreviewInput(ScreenPrimitives.tap(ScreenPoint(x, y)))
    }

    fun sendVirtualSwipe(
        normStartX: Float,
        normStartY: Float,
        normEndX: Float,
        normEndY: Float,
    ) {
        val frame = mutableVirtualPreview.value ?: return
        val start =
            ScreenPoint(
                (normStartX.coerceIn(0f, 1f) * (frame.screenWidth - 1)).toInt(),
                (normStartY.coerceIn(0f, 1f) * (frame.screenHeight - 1)).toInt(),
            )
        val end =
            ScreenPoint(
                (normEndX.coerceIn(0f, 1f) * (frame.screenWidth - 1)).toInt(),
                (normEndY.coerceIn(0f, 1f) * (frame.screenHeight - 1)).toInt(),
            )
        val command =
            if (current?.profile?.tv == null) {
                ScreenPrimitives.swipe(start, end, 300)
            } else {
                ScreenPrimitives.scroll(start, wheelTicks(end.x - start.x), wheelTicks(end.y - start.y))
            }
        sendPreviewInput(command)
    }

    /** A finger moving up scrolls down the page, like a negative wheel delta. */
    private fun wheelTicks(distance: Int) = (distance / PREVIEW_PIXELS_PER_TICK).coerceIn(-10, 10)

    /** Keeps [virtualPreview] updating while Freefall is closed. The watch renews this with every frame it asks for. */
    internal fun previewForWatch(millis: Long) {
        watchPreviewUntil = SystemClock.elapsedRealtime() + millis
    }

    fun sendPreviewInput(command: PortalCommand) {
        val attempt = current ?: return
        val session = attempt.session ?: return
        if (!owns(attempt) || !attempt.profile.detached || mutableVirtualPreview.value == null) return
        scope.launch {
            try {
                session.perform(command) { owns(attempt) && mutableVirtualPreview.value != null }
            } catch (error: CancellationException) {
                throw error
            } catch (error: Exception) {
                if (owns(attempt)) {
                    AppLog.w(TAG, "Preview input failed: ${error.javaClass.simpleName}")
                    val screen = attempt.profile.tv?.name ?: "the virtual display"
                    Toast.makeText(app, "Could not control $screen.", Toast.LENGTH_SHORT).show()
                }
            }
        }
    }

    fun interruptSession(reason: String) {
        current?.let { stopAttempt(it, reason) }
    }

    fun isSessionActive(): Boolean = mutableSession.value.active

    fun wantsMicrophone(): Boolean = wantsPhoneMicrophone() && hasMicPermission() && mutableSession.value.active

    private fun wantsPhoneMicrophone(): Boolean =
        activeProfile?.watch == null && (activeProfile?.forceLiveMic == true || settings.current.liveMic)

    fun wantsWakeLock(): Boolean = mutableSession.value.active && mutableSession.value.detached

    fun notificationSnapshot(): NotificationSnapshot {
        val state = mutableSession.value
        val virtual = state.virtualDisplay
        val paused = !state.detached && backgroundSince.value == null
        val suffix =
            when {
                state.tvName != null -> state.tvName
                state.fromWatch -> "Watch"
                state.assistantMode -> "Voice assistant"
                virtual -> "Virtual display"
                else -> "Freefall"
            }
        val title =
            when {
                paused -> "Paused · open in Freefall"
                state.phase == SessionPhase.CONNECTING -> "Connecting · $suffix"
                state.speaking -> "Speaking · $suffix"
                state.phase == SessionPhase.ACTING -> "Acting · $suffix"
                state.micIssue != null -> "Microphone unavailable · $suffix"
                state.phase == SessionPhase.THINKING -> "Thinking · $suffix"
                state.phase.notice != null -> "${state.phase.notice} · $suffix"
                state.micMuted -> "Mic off · $suffix"
                else -> "Listening · $suffix"
            }
        val details =
            when {
                state.micIssue != null -> {
                    state.micIssue
                }

                state.phase == SessionPhase.CONNECTING || state.phase == SessionPhase.SERVICE_ERROR -> {
                    state.statusLine
                }

                paused -> {
                    state.latestReply ?: "Sharing paused while Freefall is open."
                }

                state.assistantMode -> {
                    state.latestReply
                        ?: state.statusLine.ifBlank { "Listening with virtual display and spoken replies." }
                }

                state.tvName != null -> {
                    state.latestReply ?: state.statusLine.ifBlank { "Controlling ${state.tvName}." }
                }

                virtual -> {
                    state.latestReply ?: state.statusLine.ifBlank { "Operating apps on a virtual display." }
                }

                else -> {
                    state.latestReply ?: state.statusLine.ifBlank { "Sharing your screen with Skydive." }
                }
            }
        val canInterrupt = !paused && state.canInterrupt
        return NotificationSnapshot(
            title = title,
            details = details,
            pausedInApp = paused,
            micMuted = state.micMuted,
            canToggleMic = wantsPhoneMicrophone() && hasMicPermission(),
            canInterrupt = canInterrupt,
        )
    }

    private fun hasMicPermission(): Boolean =
        ContextCompat.checkSelfPermission(app, Manifest.permission.RECORD_AUDIO) == PackageManager.PERMISSION_GRANTED

    private fun microphoneProblem(attempt: SessionAttempt): String? =
        when {
            attempt.profile.watch != null -> null
            !attempt.profile.forceLiveMic && !settings.current.liveMic -> MICROPHONE_OFF
            !hasMicPermission() -> "Allow Freefall to use the microphone."
            !FreefallService.coversMicrophone(attempt.id) -> "Android did not allow background microphone access."
            else -> null
        }

    private fun createSession(
        attempt: SessionAttempt,
        budget: StartupBudget,
    ): AndroidSkydiveSession {
        val profile = attempt.profile

        fun report(
            name: String,
            error: String?,
        ) {
            scope.launch {
                if (lastAttemptId == attempt.id) {
                    routeTracker.report(name, error)
                    if (name == "shizuku-virtual") {
                        virtualDisplayStatus = error ?: "Last connection succeeded."
                        mutableScreenControl.value = mutableScreenControl.value.copy(virtualDisplayStatus = virtualDisplayStatus)
                    }
                    if (this@FreefallController.current == null) refreshScreenControl()
                }
            }
        }
        val current = settings.current
        val virtual = profile.virtualDisplay
        val tv = profile.tv
        val routes =
            if (tv != null) {
                val control =
                    LgTvControl(SsapClient(tv.address, tv.clientKey, tv.certSha256), toasts = { settings.current.tvToasts })
                listOf(
                    ScreenRoute(
                        name = tv.name,
                        transport = control,
                        capture = control::frame,
                        detached = true,
                        television = true,
                        answer = control::toast,
                        prepare = control::open,
                        release = control::close,
                    ),
                )
            } else if (virtual) {
                val display = checkNotNull(attempt.display)
                listOf(
                    ScreenRoute(
                        name = "shizuku-virtual",
                        transport = display,
                        report = { report("shizuku-virtual", it) },
                        capture = display::frame,
                        supportsPinch = true,
                        detached = true,
                        prepare = display::open,
                        release = display::close,
                    ),
                )
            } else {
                current.backends.mapNotNull { name ->
                    val report: (String?) -> Unit = { report(name, it) }
                    if (name == "portal") {
                        ScreenRoute(name, portalClient(), ::portalProblem, report)
                    } else {
                        val host = shizukuHost ?: return@mapNotNull null
                        ScreenRoute(
                            name = name,
                            transport = host.asTransport(),
                            report = report,
                            capture = host::videoFrame,
                            supportsPinch = true,
                            prepare = host::prepareForSession,
                        )
                    }
                }
            }
        val signaling =
            SkydiveSignaling(
                access = SubscriptionAccess(accountStore),
                effort = current.effort,
                replies =
                    when {
                        profile.watch != null -> SkydiveSignaling.Replies.WATCH
                        !profile.detached && overlayPermissionGranted(app) -> SkydiveSignaling.Replies.OVERLAY
                        else -> SkydiveSignaling.Replies.IN_APP
                    },
                virtualDisplay = virtual,
                ttsReplies = profile.watch?.spoken ?: (profile.forceTts || current.ttsMode != TtsMode.OFF),
                notificationsSummary = {
                    if (virtual && owns(attempt) && lockedOperationAllowed() && settings.current.shareNotificationSummary &&
                        FreefallNotificationListener.isPermissionGranted(app)
                    ) {
                        FreefallNotificationListener.formatPromptSummary()
                    } else {
                        null
                    }
                },
                customInstructions = current.customInstructions,
                television = tv != null,
                tvToasts = current.tvToasts,
            )
        return AndroidSkydiveSession(
            context = app,
            factory = webRtcFactory,
            signaler = signaling,
            routes = routes,
            settings = settings,
            backgroundSince = backgroundSince,
            forceTts = profile.forceTts,
            headset = profile.headset,
            watch = profile.watch?.microphone,
            budget = budget,
            microphone = { microphoneProblem(attempt) },
            unavailable = {
                when {
                    !owns(attempt) -> "This session has ended."
                    virtual && !lockedOperationAllowed() -> LOCKED_SETUP
                    !accountStore.signedIn -> "Freefall stopped because you signed out of ChatGPT."
                    else -> null
                }
            },
            onOpenApp = open@{ openSettings ->
                if ((!owns(attempt) && this@FreefallController.current != null) || keyguard.isKeyguardLocked) return@open
                val intent =
                    Intent(app, MainActivity::class.java).apply {
                        addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP)
                        if (openSettings) putExtra(MainActivity.EXTRA_OPEN_SETTINGS, true)
                    }
                app.startActivity(intent)
            },
            onEndRequested = { if (owns(attempt)) endSession() },
            onMuteChanged = { muted ->
                if (owns(attempt)) mutableSession.value = mutableSession.value.copy(micMuted = muted)
            },
            onMicrophoneIssue = { issue ->
                // Typing with the microphone turned off is a choice, not a fault.
                val fault = issue.takeUnless { it == MICROPHONE_OFF }
                if (owns(attempt)) mutableSession.value = mutableSession.value.copy(micIssue = fault)
            },
            onSpeakingChanged = { speaking ->
                if (owns(attempt)) mutableSession.value = mutableSession.value.copy(speaking = speaking)
            },
            onReply = { reply ->
                if (owns(attempt)) {
                    mutableSession.value = mutableSession.value.copy(latestReply = reply, repliedAt = System.currentTimeMillis())
                }
            },
            watchWantsPreview = { SystemClock.elapsedRealtime() < watchPreviewUntil },
            onPreviewFrame = { frame ->
                scope.launch {
                    if (owns(attempt)) mutableVirtualPreview.value = frame
                }
            },
        )
    }

    /** Sends multicast over Wi-Fi or Ethernet even when a VPN or mobile data is the default network. */
    private fun useLocalNetwork(socket: DatagramSocket) {
        val connectivity = app.getSystemService(ConnectivityManager::class.java) ?: return

        @Suppress("DEPRECATION") // There is no synchronous replacement for listing networks.
        val local =
            connectivity.allNetworks.firstOrNull { network ->
                val capabilities = connectivity.getNetworkCapabilities(network) ?: return@firstOrNull false
                !capabilities.hasTransport(NetworkCapabilities.TRANSPORT_VPN) &&
                    (
                        capabilities.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) ||
                            capabilities.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET)
                    )
            } ?: return
        try {
            local.bindSocket(socket)
        } catch (error: IOException) {
            AppLog.w(TAG, "Searching for TVs on the default network", error)
        }
    }

    private fun portalClient() =
        PortalClient(
            port = settings.current.portalPort,
            token = { settings.portalToken() ?: error("Save Portal's token in Freefall settings.") },
            identity = portalIdentity,
            client = portalHttp,
        )

    private suspend fun portalProblem(): String? =
        if (settings.portalToken() == null) "Save Portal's token in settings to use Portal." else portalClient().problem()

    private fun probeShizukuRoute(status: String?): ScreenRouteStatus =
        routeTracker.probe(
            access = status,
            virtualDisplay = settings.current.virtualDisplay && virtualDisplaySupported,
        )

    private suspend fun probePortalRoute(): ScreenRouteStatus {
        val problem = portalProblem()
        return when {
            problem == null -> {
                ScreenRouteStatus(
                    "portal",
                    "Portal",
                    ScreenRouteStatus.Health.READY,
                    "Connected on port ${settings.current.portalPort}.",
                )
            }

            !settings.current.hasPortalToken -> {
                ScreenRouteStatus("portal", "Portal", ScreenRouteStatus.Health.SETUP_NEEDED, problem)
            }

            else -> {
                ScreenRouteStatus("portal", "Portal", ScreenRouteStatus.Health.ERROR, problem)
            }
        }
    }

    private companion object {
        const val TAG = "FreefallController"
        const val PREVIEW_PIXELS_PER_TICK = 60
        const val MICROPHONE_OFF = "The microphone is off in Freefall."
        const val LOCKED_SETUP = "Unlock your phone and enable Allow use while locked in Freefall’s Voice assistant settings."
    }
}
