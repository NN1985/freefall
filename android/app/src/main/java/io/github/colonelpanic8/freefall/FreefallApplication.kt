package io.github.colonelpanic8.freefall

import android.app.Application
import android.os.Build
import io.github.colonelpanic8.freefall.auth.ChatGptAccountStore
import io.github.colonelpanic8.freefall.auth.SecretStore
import io.github.colonelpanic8.freefall.control.ShizukuControlHost
import io.github.colonelpanic8.freefall.data.FreefallSettings
import io.github.colonelpanic8.freefall.service.FreefallService
import io.github.colonelpanic8.freefall.service.FreefallServiceHost
import io.github.colonelpanic8.freefall.service.NotificationSnapshot
import io.github.colonelpanic8.freefall.skydive.ScreenWebRtcFactory
import io.github.colonelpanic8.freefall.tv.LgTvStore
import io.github.colonelpanic8.freefall.watch.WatchCompanion
import kotlinx.coroutines.flow.MutableStateFlow

class FreefallApplication :
    Application(),
    FreefallServiceHost {
    /** Null while Freefall's MainActivity is visible; [android.os.SystemClock.uptimeMillis] once the user leaves Freefall. */
    val backgroundSince = MutableStateFlow<Long?>(0L)

    val settings by lazy { FreefallSettings(this) }
    val accountStore by lazy { ChatGptAccountStore(this) }
    val tvStore by lazy { LgTvStore(SecretStore(this)) }
    val webRtcFactory by lazy { ScreenWebRtcFactory(this) }

    val shizukuHost: ShizukuControlHost? by lazy {
        if (Build.VERSION.SDK_INT >= 30) {
            ShizukuControlHost(this)
        } else {
            null
        }
    }

    val controller: FreefallController by lazy {
        FreefallController(
            app = this,
            settings = settings,
            accountStore = accountStore,
            tvStore = tvStore,
            shizukuHost = shizukuHost,
            webRtcFactory = webRtcFactory,
            backgroundSince = backgroundSince,
        )
    }

    val watchCompanion by lazy { WatchCompanion(this, controller) }

    override fun onCreate() {
        super.onCreate()
        FreefallService.ensureChannel(this)
    }

    override fun isSessionActive(): Boolean = controller.isSessionActive()

    override fun wantsMicrophone(): Boolean = controller.wantsMicrophone()

    override fun wantsWakeLock(): Boolean = controller.wantsWakeLock()

    override fun notificationSnapshot(): NotificationSnapshot = controller.notificationSnapshot()

    override fun onEndFromNotification() = controller.endSession()

    override fun onToggleMuteFromNotification() = controller.toggleMute()

    override fun onInterruptFromNotification() = controller.interruptCurrentOutput()

    override fun onServiceStoppedUnexpectedly(reason: String) = controller.interruptSession(reason)
}
