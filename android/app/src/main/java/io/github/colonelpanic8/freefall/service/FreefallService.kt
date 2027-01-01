package io.github.colonelpanic8.freefall.service

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.PowerManager
import androidx.core.app.NotificationCompat
import androidx.core.app.ServiceCompat
import androidx.core.content.ContextCompat
import io.github.colonelpanic8.freefall.MainActivity
import io.github.colonelpanic8.freefall.R
import io.github.colonelpanic8.freefall.data.AppLog

data class NotificationSnapshot(
    val title: String,
    val details: String,
    val pausedInApp: Boolean,
    val micMuted: Boolean,
    val canToggleMic: Boolean,
    val canInterrupt: Boolean = false,
)

interface FreefallServiceHost {
    fun isSessionActive(): Boolean

    fun wantsMicrophone(): Boolean

    fun wantsWakeLock(): Boolean = false

    fun notificationSnapshot(): NotificationSnapshot

    fun onEndFromNotification()

    fun onToggleMuteFromNotification()

    fun onInterruptFromNotification() {}

    fun onServiceStoppedUnexpectedly(reason: String)
}

class FreefallService : Service() {
    private val handler = Handler(Looper.getMainLooper())
    private var coverage = ServiceCoverage.NONE
    private var boundMicrophone = false
    private var requestedMicrophone = false
    private var owner = 0L
    private var latestStart = 0
    private var ownerStart = 0
    private var lastContent: NotificationSnapshot? = null
    private var wakeLock: PowerManager.WakeLock? = null
    private val host get() = application as? FreefallServiceHost

    private val ticker =
        object : Runnable {
            override fun run() {
                if (coverage == ServiceCoverage.NONE) return
                refresh()
                handler.postDelayed(this, 1_000L)
            }
        }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(
        intent: Intent?,
        flags: Int,
        startId: Int,
    ): Int {
        latestStart = startId
        val id = intent?.getLongExtra(EXTRA_ATTEMPT, 0L) ?: 0L
        if (intent?.action != null) {
            if (id == owner && id == gate.current?.id) {
                when (intent.action) {
                    ACTION_END -> host?.onEndFromNotification()
                    ACTION_TOGGLE_MIC -> host?.onToggleMuteFromNotification()
                    ACTION_INTERRUPT -> host?.onInterruptFromNotification()
                }
            }
            if (gate.canStop) stopCoverage()
            return START_NOT_STICKY
        }
        val ownsStart = gate.current?.id == id
        if (ownsStart) {
            owner = id
            ownerStart = startId
            instance = this
        }
        if (ownsStart || coverage == ServiceCoverage.NONE) {
            if (!promote()) {
                gate.delivered(id, ServiceBinding(ServiceCoverage.NONE, false))
                if (gate.canStop || ownsStart) stopCoverage()
                return START_NOT_STICKY
            }
        }
        gate.delivered(id, ServiceBinding(coverage, boundMicrophone))
        if (gate.canStop) {
            stopCoverage()
        } else {
            handler.removeCallbacks(ticker)
            handler.post(ticker)
        }
        return START_NOT_STICKY
    }

    private fun refresh() {
        val currentHost = host ?: return
        if (owner != gate.current?.id || !currentHost.isSessionActive()) {
            if (gate.canStop) stopCoverage()
            return
        }
        val content = currentHost.notificationSnapshot()
        val wantedMic = currentHost.wantsMicrophone()
        syncWakeLock(currentHost.wantsWakeLock())
        try {
            if (wantedMic != requestedMicrophone) {
                bind(buildNotification(content), coverage, wantedMic)
            } else if (content != lastContent) {
                getSystemService(NotificationManager::class.java)
                    .notify(NOTIFICATION_ID, buildNotification(content))
            }
            lastContent = content
        } catch (error: RuntimeException) {
            AppLog.w("FreefallService", "Could not update foreground coverage", error)
            if (wantedMic != requestedMicrophone) {
                requestedMicrophone = wantedMic
                boundMicrophone = false
                gate.current?.takeIf { it.id == owner }?.binding = ServiceBinding(coverage, microphone = false)
            }
        }
    }

    private fun promote(): Boolean {
        ensureChannel(this)
        if (tryPromote(ServiceCoverage.LONG_RUNNING)) return true
        if (Build.VERSION.SDK_INT >= 34 && tryPromote(ServiceCoverage.SHORT_SERVICE)) return true
        return false
    }

    private fun tryPromote(mode: ServiceCoverage): Boolean {
        val content =
            host?.notificationSnapshot()
                ?: NotificationSnapshot("Freefall · Connecting", "Sharing your screen", false, false, false)
        val wantedMic = host?.wantsMicrophone() == true
        try {
            bind(buildNotification(content), mode, wantedMic)
            lastContent = content
        } catch (_: SecurityException) {
            return false
        } catch (_: IllegalStateException) {
            return false
        }
        coverage = mode
        syncWakeLock(host?.wantsWakeLock() == true)
        return true
    }

    private fun bind(
        notification: Notification,
        mode: ServiceCoverage,
        wantedMic: Boolean,
    ) {
        var refused = false
        if (Build.VERSION.SDK_INT < 30) {
            startForeground(NOTIFICATION_ID, notification)
        } else {
            val baseType =
                when {
                    Build.VERSION.SDK_INT < 34 -> 0
                    mode == ServiceCoverage.SHORT_SERVICE -> ServiceInfo.FOREGROUND_SERVICE_TYPE_SHORT_SERVICE
                    else -> ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE
                }
            if (wantedMic && mode == ServiceCoverage.LONG_RUNNING) {
                try {
                    startForeground(NOTIFICATION_ID, notification, baseType or ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE)
                } catch (_: SecurityException) {
                    refused = true
                    startForeground(NOTIFICATION_ID, notification, baseType)
                }
            } else {
                refused = wantedMic
                startForeground(NOTIFICATION_ID, notification, baseType)
            }
        }
        requestedMicrophone = wantedMic
        boundMicrophone = wantedMic && !refused
        gate.current?.takeIf { it.id == owner }?.binding = ServiceBinding(mode, boundMicrophone)
    }

    private fun buildNotification(snapshot: NotificationSnapshot): Notification {
        val openIntent =
            PendingIntent.getActivity(
                this,
                0,
                Intent(this, MainActivity::class.java).apply {
                    addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP)
                },
                PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
            )

        fun actionIntent(actionName: String): PendingIntent =
            PendingIntent.getService(
                this,
                owner.hashCode(),
                Intent(this, FreefallService::class.java).apply {
                    action = actionName
                    putExtra(EXTRA_ATTEMPT, owner)
                },
                PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
            )
        val builder =
            NotificationCompat
                .Builder(this, CHANNEL_ID)
                .setSmallIcon(R.drawable.ic_stat_freefall)
                .setContentTitle(snapshot.title)
                .setContentText(snapshot.details)
                .setStyle(NotificationCompat.BigTextStyle().bigText(snapshot.details))
                .setOngoing(true)
                .setSilent(true)
                .setShowWhen(false)
                .setContentIntent(openIntent)
                .setForegroundServiceBehavior(NotificationCompat.FOREGROUND_SERVICE_IMMEDIATE)
                .addAction(0, "End Freefall", actionIntent(ACTION_END))
                .setPriority(NotificationCompat.PRIORITY_LOW)

        if (snapshot.canInterrupt) {
            builder.addAction(0, "Interrupt", actionIntent(ACTION_INTERRUPT))
        }
        if (!snapshot.pausedInApp && snapshot.canToggleMic) {
            builder.addAction(0, if (snapshot.micMuted) "Unmute" else "Mute", actionIntent(ACTION_TOGGLE_MIC))
        } else if (snapshot.pausedInApp) {
            builder.addAction(0, "Open", openIntent)
        }
        return builder.build()
    }

    private fun syncWakeLock(needed: Boolean) {
        if (needed) {
            if (wakeLock?.isHeld == true) return
            val pm = getSystemService(PowerManager::class.java) ?: return
            wakeLock =
                pm.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, WAKE_LOCK_TAG).apply {
                    setReferenceCounted(false)
                    acquire(WAKE_LOCK_MAX_MILLIS)
                }
        } else {
            releaseWakeLock()
        }
    }

    private fun releaseWakeLock() {
        val held = wakeLock ?: return
        wakeLock = null
        try {
            if (held.isHeld) held.release()
        } catch (error: RuntimeException) {
            AppLog.w("FreefallService", "Wake lock release failed", error)
        }
    }

    private fun stopCoverage() {
        releaseWakeLock()
        coverage = ServiceCoverage.NONE
        ServiceCompat.stopForeground(this, ServiceCompat.STOP_FOREGROUND_REMOVE)
        stopSelf(latestStart)
    }

    override fun onDestroy() {
        releaseWakeLock()
        handler.removeCallbacks(ticker)
        val unexpected = coverage != ServiceCoverage.NONE && gate.current?.id == owner && host?.isSessionActive() == true
        coverage = ServiceCoverage.NONE
        if (instance === this) instance = null
        if (unexpected) {
            host?.onServiceStoppedUnexpectedly("Android stopped Freefall's background session service.")
        }
        super.onDestroy()
    }

    override fun onTimeout(startId: Int) = timedOut(startId)

    override fun onTimeout(
        startId: Int,
        fgsType: Int,
    ) = timedOut(startId)

    private fun timedOut(startId: Int) {
        if (startId < ownerStart || gate.current?.id != owner || coverage == ServiceCoverage.NONE) return
        if (host?.isSessionActive() == true) {
            if (tryPromote(ServiceCoverage.LONG_RUNNING)) return
            host?.onServiceStoppedUnexpectedly(START_DENIED)
        }
        stopCoverage()
    }

    companion object {
        private const val CHANNEL_ID = "freefall.session"
        private const val NOTIFICATION_ID = 77
        private const val EXTRA_ATTEMPT = "attempt_id"
        private const val ACTION_END = "io.github.colonelpanic8.freefall.END"
        private const val ACTION_TOGGLE_MIC = "io.github.colonelpanic8.freefall.TOGGLE_MIC"
        private const val ACTION_INTERRUPT = "io.github.colonelpanic8.freefall.INTERRUPT"
        private const val START_DENIED = "Android did not allow Freefall to keep running in the background."
        private const val WAKE_LOCK_TAG = "freefall:virtual_display"
        private const val WAKE_LOCK_MAX_MILLIS = 60L * 60L * 1000L
        private val gate = ForegroundServiceGate()
        private var instance: FreefallService? = null

        internal fun coversMicrophone(id: Long): Boolean =
            gate.current
                ?.takeIf { it.id == id }
                ?.binding
                ?.microphone == true

        fun ensureChannel(context: Context) {
            if (Build.VERSION.SDK_INT < Build.VERSION_CODES.O) return
            context.getSystemService(NotificationManager::class.java).createNotificationChannel(
                NotificationChannel(CHANNEL_ID, "Live screen session", NotificationManager.IMPORTANCE_LOW).apply {
                    description = "Shown while Freefall is sharing your screen with Skydive."
                },
            )
        }

        fun retryUpgrade(context: Context) {
            val service = instance ?: return
            if (gate.current?.id != service.owner || service.coverage == ServiceCoverage.NONE) return
            val host = context.applicationContext as? FreefallServiceHost ?: return
            if (!host.isSessionActive()) return
            if (service.coverage == ServiceCoverage.SHORT_SERVICE || (host.wantsMicrophone() && !service.boundMicrophone)) {
                service.tryPromote(ServiceCoverage.LONG_RUNNING)
            }
        }

        internal suspend fun ensureStarted(
            context: Context,
            id: Long,
        ): ServiceBinding {
            val request = gate.starting(id)
            try {
                val intent = Intent(context, FreefallService::class.java).putExtra(EXTRA_ATTEMPT, id)
                checkNotNull(ContextCompat.startForegroundService(context, intent))
            } catch (_: RuntimeException) {
                gate.delivered(id, ServiceBinding(ServiceCoverage.NONE, false))
            }
            return request.promoted.await()
        }

        internal fun stop(
            context: Context,
            id: Long,
        ) {
            if (gate.stop(id)) context.stopService(Intent(context, FreefallService::class.java))
        }
    }
}
