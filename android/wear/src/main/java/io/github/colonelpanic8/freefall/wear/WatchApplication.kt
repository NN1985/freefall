package io.github.colonelpanic8.freefall.wear

import android.app.Application

class WatchApplication : Application() {
    val client by lazy { PhoneClient(this) }
}
