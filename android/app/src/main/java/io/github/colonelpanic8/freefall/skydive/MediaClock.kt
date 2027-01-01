package io.github.colonelpanic8.freefall.skydive

import android.os.SystemClock

/**
 * WebRTC stamps media with NTP time from a clock that stops while the phone sleeps. It reads the wall clock only once
 * per process, at the first setRemoteDescription, so later sessions can lag the wall clock by hours.
 */
internal class MediaClock(
    wallMillis: () -> Long = System::currentTimeMillis,
    uptimeMillis: () -> Long = SystemClock::uptimeMillis,
) {
    private val ntpAtBoot by lazy { wallMillis() - uptimeMillis() + NTP_EPOCH_MILLIS }

    /** Call right before every setRemoteDescription. Only the first call reads the wall clock. */
    fun anchor(): Long = ntpAtBoot

    /** Converts a capture time reported by Skydive to [SystemClock.uptimeMillis]. */
    fun uptimeMillis(ntpMillis: Long): Long = ntpMillis - ntpAtBoot

    companion object {
        private const val NTP_EPOCH_MILLIS = 2_208_988_800_000L

        /** Matches WebRTC, which keeps one offset for the whole process. */
        val process = MediaClock()
    }
}
