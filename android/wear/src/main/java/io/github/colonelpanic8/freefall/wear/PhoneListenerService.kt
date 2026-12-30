package io.github.colonelpanic8.freefall.wear

import com.google.android.gms.wearable.MessageEvent
import com.google.android.gms.wearable.WearableListenerService

/** Receives replies even when the app is closed, so a long task can finish with the wrist down. */
class PhoneListenerService : WearableListenerService() {
    override fun onMessageReceived(event: MessageEvent) {
        (application as WatchApplication).client.receive(event.path, event.data)
    }
}
