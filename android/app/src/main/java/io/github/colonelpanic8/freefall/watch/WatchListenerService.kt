package io.github.colonelpanic8.freefall.watch

import com.google.android.gms.wearable.ChannelClient
import com.google.android.gms.wearable.MessageEvent
import com.google.android.gms.wearable.WearableListenerService
import io.github.colonelpanic8.freefall.FreefallApplication

/** Google Play services starts this when the watch calls, even if Freefall is closed and the phone is locked. */
class WatchListenerService : WearableListenerService() {
    private val companion get() = (application as FreefallApplication).watchCompanion

    override fun onMessageReceived(event: MessageEvent) {
        if (event.path == WatchLink.COMMAND) companion.onCommand(event.sourceNodeId, event.data)
    }

    override fun onChannelOpened(channel: ChannelClient.Channel) {
        if (channel.path == WatchLink.AUDIO) companion.onAudio(channel)
    }
}
