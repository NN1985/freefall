package io.github.colonelpanic8.freefall.wear

import android.Manifest
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.result.contract.ActivityResultContracts

class MainActivity : ComponentActivity() {
    private val client get() = (application as WatchApplication).client
    private var listenOnResume = false

    private val permissions =
        registerForActivityResult(ActivityResultContracts.RequestMultiplePermissions()) { granted ->
            if (granted[Manifest.permission.RECORD_AUDIO] == true) client.listen()
        }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        listenOnResume = savedInstanceState == null && intent.action == ACTION_LISTEN
        setContent {
            FreefallWatchApp(
                client = client,
                onListen = ::listen,
                onShowScreen = { startActivity(Intent(this, ScreenActivity::class.java)) },
            )
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        listenOnResume = intent.action == ACTION_LISTEN
    }

    override fun onStart() {
        super.onStart()
        client.activityStarted()
    }

    override fun onResume() {
        super.onResume()
        val listen = listenOnResume
        listenOnResume = false
        client.resume(listen = listen && canRecord())
        if (listen && !canRecord()) listen()
    }

    override fun onStop() {
        client.activityStopped()
        super.onStop()
    }

    private fun listen() {
        if (canRecord()) {
            client.listen()
            return
        }
        val wanted = mutableListOf(Manifest.permission.RECORD_AUDIO)
        if (Build.VERSION.SDK_INT >= 33) wanted += Manifest.permission.POST_NOTIFICATIONS
        permissions.launch(wanted.toTypedArray())
    }

    private fun canRecord() = checkSelfPermission(Manifest.permission.RECORD_AUDIO) == PackageManager.PERMISSION_GRANTED

    companion object {
        private const val ACTION_LISTEN = "io.github.colonelpanic8.freefall.wear.LISTEN"

        fun listenIntent(context: Context): Intent = Intent(context, MainActivity::class.java).setAction(ACTION_LISTEN)
    }
}
