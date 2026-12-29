package io.github.colonelpanic8.freefall

import android.Manifest
import android.content.ActivityNotFoundException
import android.content.ComponentName
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import android.os.PowerManager
import android.os.SystemClock
import android.service.voice.VoiceInteractionService
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.core.content.ContextCompat
import io.github.colonelpanic8.freefall.assistant.FreefallVoiceInteractionService
import io.github.colonelpanic8.freefall.notifications.FreefallNotificationListener
import io.github.colonelpanic8.freefall.service.FreefallService
import io.github.colonelpanic8.freefall.skydive.overlay.overlayPermissionGranted
import io.github.colonelpanic8.freefall.ui.DictateSpeech
import io.github.colonelpanic8.freefall.ui.DictationResult
import io.github.colonelpanic8.freefall.ui.FreefallApp
import io.github.colonelpanic8.freefall.ui.FreefallTheme
import io.github.colonelpanic8.freefall.ui.TvActions

class MainActivity : ComponentActivity() {
    private val freefall get() = application as FreefallApplication
    private var settingsOpen by mutableStateOf(false)
    private var permissionRevision by mutableIntStateOf(0)
    private var pendingPrompt: String? = null
    private var pendingVoiceAssistant = false
    private var awaitingMicPermission = false
    private var dictating = false

    private val micPermission =
        registerForActivityResult(ActivityResultContracts.RequestPermission()) { granted ->
            val waiting = awaitingMicPermission
            val prompt = pendingPrompt
            val voiceAssistant = pendingVoiceAssistant
            awaitingMicPermission = false
            pendingPrompt = null
            pendingVoiceAssistant = false
            permissionRevision++
            if (!waiting) return@registerForActivityResult
            if (!granted && (voiceAssistant || prompt == null)) {
                Toast.makeText(this, "Allow microphone access or type a request to start Freefall.", Toast.LENGTH_LONG).show()
            } else if (voiceAssistant) {
                freefall.controller.startVoiceAssistant(prompt, ::returnToSharedApp)
            } else {
                freefall.controller.startOrFollowUp(prompt, ::returnToSharedApp)
            }
        }

    private var afterLocalNetwork: (() -> Unit)? = null
    private val localNetworkPermission =
        registerForActivityResult(ActivityResultContracts.RequestPermission()) { granted ->
            val action = afterLocalNetwork
            afterLocalNetwork = null
            if (granted) {
                action?.invoke()
            } else {
                freefall.controller.tvSetup.fail("Allow Freefall to use nearby devices in Android settings to reach your TV.")
            }
        }

    private val notificationPermission =
        registerForActivityResult(ActivityResultContracts.RequestPermission()) {
            permissionRevision++
        }

    private val dictation =
        registerForActivityResult(DictateSpeech()) { result ->
            dictating = false
            when (result) {
                is DictationResult.Heard -> submit(result.text)
                DictationResult.Cancelled -> Unit
                is DictationResult.Failed -> Toast.makeText(this, result.reason, Toast.LENGTH_LONG).show()
            }
        }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        if (onSessionDisplay()) {
            finish()
            return
        }
        enableEdgeToEdge()
        handleIntent(intent)
        requestNotificationPermissionIfNeeded()
        val controller = freefall.controller
        val tvActions =
            TvActions(
                select = controller.settings::setTvTarget,
                find = { withLocalNetwork { controller.tvSetup.find() } },
                choose = { tv -> withLocalNetwork { controller.tvSetup.choose(tv) } },
                pairAddress = { address -> withLocalNetwork { controller.tvSetup.pairAddress(address) } },
                cancel = controller.tvSetup::cancel,
                forget = controller::forgetTv,
                setToasts = controller.settings::setTvToasts,
            )
        setContent {
            val settings by controller.settings.state.collectAsState()
            val session by controller.sessionState.collectAsState()
            val virtualPreview by controller.virtualPreview.collectAsState()
            val account by controller.account.collectAsState()
            val signInState by controller.signInState.collectAsState()
            val screenControl by controller.screenControl.collectAsState()
            val tvs by controller.tvStore.tvs.collectAsState()
            val tvSetup by controller.tvSetup.state.collectAsState()
            // Read permissionRevision to re-evaluate overlay, notification listener, and battery grants after returning from settings.
            val canDrawOverlay = permissionRevision >= 0 && overlayPermissionGranted(this)
            val canReadNotifications = permissionRevision >= 0 && FreefallNotificationListener.isPermissionGranted(this)
            val ignoringBatteryOptimizations =
                permissionRevision >= 0 &&
                    getSystemService(PowerManager::class.java)?.isIgnoringBatteryOptimizations(packageName) == true

            FreefallTheme(mode = settings.themeMode) {
                FreefallApp(
                    session = session,
                    virtualPreview = virtualPreview,
                    settings = settings,
                    account = account,
                    signInState = signInState,
                    screenControl = screenControl,
                    canDrawOverlay = canDrawOverlay,
                    canReadNotifications = canReadNotifications,
                    ignoringBatteryOptimizations = ignoringBatteryOptimizations,
                    shizukuSupported = freefall.shizukuHost != null,
                    virtualDisplaySupported = controller.virtualDisplaySupported,
                    settingsOpen = settingsOpen,
                    onOpenSettings = { settingsOpen = true },
                    onCloseSettings = { settingsOpen = false },
                    onStartSignIn = controller::startSignIn,
                    onCancelSignIn = controller::cancelSignIn,
                    onSignOut = controller::signOut,
                    onRequestShizuku = controller::requestShizukuAccess,
                    onOpenShizuku = controller::openShizukuApp,
                    onRestartShizuku = controller::restartShizukuHelper,
                    onRefreshRoutes = controller::refreshScreenControl,
                    onSavePortal = { port, token ->
                        controller.settings.setPortalPort(port)
                        if (token.isNotBlank()) controller.settings.setPortalToken(token)
                    },
                    onLiveMicChange = controller.settings::setLiveMic,
                    onEffortChange = controller.settings::setEffort,
                    onCustomInstructionsChange = controller.settings::setCustomInstructions,
                    onPreferredRouteChange = { first ->
                        controller.settings.setBackends(if (first == "portal") listOf("portal", "shizuku") else listOf("shizuku", "portal"))
                        controller.refreshScreenControl()
                    },
                    onVirtualDisplayChange = { enabled ->
                        controller.settings.setVirtualDisplay(enabled)
                        controller.refreshScreenControl()
                    },
                    onAssistantHandsFreeChange = controller.settings::setAssistantHandsFree,
                    onAllowLockedChange = controller.settings::setAllowLockedAssistant,
                    onNotificationSummaryChange = controller.settings::setShareNotificationSummary,
                    onRequestMicrophone = { micPermission.launch(Manifest.permission.RECORD_AUDIO) },
                    microphoneGranted =
                        permissionRevision >= 0 && ContextCompat.checkSelfPermission(
                            this,
                            Manifest.permission.RECORD_AUDIO,
                        ) == PackageManager.PERMISSION_GRANTED,
                    defaultAssistant =
                        permissionRevision >= 0 &&
                            VoiceInteractionService.isActiveService(
                                this,
                                ComponentName(this, FreefallVoiceInteractionService::class.java),
                            ),
                    onTtsModeChange = controller.settings::setTtsMode,
                    onAssistantRetriggerInterruptChange = controller.settings::setAssistantRetriggerInterrupt,
                    onVirtualTap = controller::sendVirtualTap,
                    onVirtualSwipe = controller::sendVirtualSwipe,
                    onPreviewInput = controller::sendPreviewInput,
                    onFloatingPillChange = controller.settings::setFloatingPill,
                    onRestModeChange = controller.settings::setRestMode,
                    onTapFeedbackChange = controller.settings::setTapFeedback,
                    onShowInkChange = controller.settings::setShowInk,
                    onClearOnStopChange = controller.settings::setClearOnStop,
                    onThemeModeChange = controller.settings::setThemeMode,
                    onSubmit = ::submit,
                    onStartVoiceAssistant = ::launchVoiceAssistant,
                    onDictate = ::launchDictation,
                    onResume = ::returnToSharedApp,
                    onInterrupt = controller::interruptCurrentOutput,
                    onEndSession = controller::endSession,
                    onDismissError = controller::clearErrorBanner,
                    tvs = tvs,
                    tvSetup = tvSetup,
                    tvActions = tvActions,
                )
            }
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        handleIntent(intent)
    }

    private fun handleIntent(intent: Intent?) {
        if (intent == null) return
        if (intent.getBooleanExtra(EXTRA_OPEN_SETTINGS, false)) {
            settingsOpen = true
        }
    }

    private fun onSessionDisplay(): Boolean =
        Build.VERSION.SDK_INT >= 30 &&
            display?.let { freefall.controller.isSessionDisplay(it.displayId) } == true

    override fun onStart() {
        super.onStart()
        freefall.backgroundSince.value = null
        freefall.shizukuHost?.attach(this)
    }

    override fun onResume() {
        super.onResume()
        if (onSessionDisplay()) {
            finish()
            return
        }
        permissionRevision++
        FreefallService.retryUpgrade(this)
        freefall.shizukuHost?.onHostResumed()
        freefall.controller.refreshScreenControl()
    }

    override fun onStop() {
        freefall.shizukuHost?.detach(this)
        if (!dictating) freefall.backgroundSince.value = SystemClock.uptimeMillis()
        super.onStop()
    }

    private fun submit(text: String?) {
        val controller = freefall.controller
        val needsMic =
            !controller.sessionState.value.active &&
                controller.settings.current.liveMic &&
                ContextCompat.checkSelfPermission(this, Manifest.permission.RECORD_AUDIO) != PackageManager.PERMISSION_GRANTED
        if (needsMic) {
            pendingPrompt = text
            pendingVoiceAssistant = false
            awaitingMicPermission = true
            micPermission.launch(Manifest.permission.RECORD_AUDIO)
        } else {
            startOrFollowUp(text)
        }
    }

    private fun startOrFollowUp(text: String?) {
        val controller = freefall.controller
        val start = { controller.startOrFollowUp(text, ::returnToSharedApp) }
        val startsOnTv = !controller.sessionState.value.active && controller.selectedTv != null
        if (startsOnTv) withLocalNetwork(start) else start()
    }

    /** Android 17 blocks same-network devices until the user allows them. */
    private fun withLocalNetwork(action: () -> Unit) {
        val allowed =
            Build.VERSION.SDK_INT < 37 ||
                ContextCompat.checkSelfPermission(this, Manifest.permission.ACCESS_LOCAL_NETWORK) == PackageManager.PERMISSION_GRANTED
        if (allowed) {
            action()
        } else {
            afterLocalNetwork = action
            localNetworkPermission.launch(Manifest.permission.ACCESS_LOCAL_NETWORK)
        }
    }

    private fun launchVoiceAssistant() {
        val controller = freefall.controller
        val needsMic =
            !controller.sessionState.value.active &&
                ContextCompat.checkSelfPermission(this, Manifest.permission.RECORD_AUDIO) != PackageManager.PERMISSION_GRANTED
        if (needsMic) {
            pendingPrompt = null
            pendingVoiceAssistant = true
            awaitingMicPermission = true
            micPermission.launch(Manifest.permission.RECORD_AUDIO)
        } else {
            controller.startVoiceAssistant(prompt = null, returnToSharedApp = ::returnToSharedApp)
        }
    }

    private fun launchDictation() {
        dictating = true
        try {
            dictation.launch("What should Freefall do?")
        } catch (_: ActivityNotFoundException) {
            dictating = false
            Toast.makeText(this, "No speech recognition app is installed.", Toast.LENGTH_LONG).show()
        }
    }

    private fun returnToSharedApp() {
        if (!isDestroyed && !isFinishing && !moveTaskToBack(true)) {
            Toast.makeText(this, "Switch to the app you want to share to resume Freefall.", Toast.LENGTH_LONG).show()
        }
    }

    private fun requestNotificationPermissionIfNeeded() {
        if (Build.VERSION.SDK_INT >= 33 &&
            ContextCompat.checkSelfPermission(this, Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
        ) {
            notificationPermission.launch(Manifest.permission.POST_NOTIFICATIONS)
        }
    }

    companion object {
        const val EXTRA_OPEN_SETTINGS = "io.github.colonelpanic8.freefall.OPEN_SETTINGS"
    }
}
