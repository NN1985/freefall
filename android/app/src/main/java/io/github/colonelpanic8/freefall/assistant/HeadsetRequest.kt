package io.github.colonelpanic8.freefall.assistant

import android.Manifest
import android.bluetooth.BluetoothDevice
import android.bluetooth.BluetoothHeadset
import android.bluetooth.BluetoothManager
import android.bluetooth.BluetoothProfile
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.media.AudioDeviceInfo
import android.media.AudioManager
import android.os.Build
import android.speech.RecognizerIntent
import androidx.annotation.RequiresApi
import io.github.colonelpanic8.freefall.data.AppLog
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.withTimeoutOrNull

internal class HeadsetRequest(
    private val address: String?,
    private val profile: Int,
    private val device: BluetoothDevice? = null,
) {
    internal class Device(
        val id: Int,
        val type: Int,
        val address: String,
    )

    @RequiresApi(31)
    fun choose(
        devices: List<Device>,
        activeId: Int?,
    ): Int? {
        val compatible =
            devices.filter {
                when (profile) {
                    BluetoothProfile.HEADSET -> it.type == AudioDeviceInfo.TYPE_BLUETOOTH_SCO
                    BluetoothProfile.LE_AUDIO -> it.type == AudioDeviceInfo.TYPE_BLE_HEADSET
                    else -> it.type == AudioDeviceInfo.TYPE_BLUETOOTH_SCO || it.type == AudioDeviceInfo.TYPE_BLE_HEADSET
                }
            }
        val candidates =
            if (address.isAnonymous()) {
                compatible
            } else {
                compatible.filter { it.address.equals(address, ignoreCase = true) }.ifEmpty {
                    compatible.filter { matchesMaskedAddress(address.orEmpty(), it.address) }
                }
            }
        return candidates.singleOrNull()?.id ?: candidates.firstOrNull { it.id == activeId }?.id
    }

    private fun String?.isAnonymous() = isNullOrBlank() || this == "02:00:00:00:00:00" || this == "00:00:00:00:00:00"

    // Android can give the app a full BluetoothDevice address but mask AudioDeviceInfo octets with XX.
    private fun matchesMaskedAddress(
        request: String,
        candidate: String,
    ): Boolean {
        if (candidate.isAnonymous()) return true
        val a = request.split(':')
        val b = candidate.split(':')
        return a.size == 6 && b.size == 6 &&
            a.indices.all {
                a[it].equals(b[it], true) || a[it].equals("XX", true) || b[it].equals("XX", true)
            }
    }

    @RequiresApi(31)
    private fun find(
        devices: List<AudioDeviceInfo>,
        activeId: Int? = null,
    ): AudioDeviceInfo? {
        val id = choose(devices.map { Device(it.id, it.type, it.address) }, activeId) ?: return null
        return devices.firstOrNull { it.id == id }
    }

    fun preferredInput(audio: AudioManager): AudioDeviceInfo? {
        if (Build.VERSION.SDK_INT < 31) return null
        return runCatching { find(audio.getDevices(AudioManager.GET_DEVICES_INPUTS).toList()) }
            .onFailure { AppLog.w(TAG, "Could not query headset microphones") }
            .getOrNull()
    }

    suspend fun select(context: Context): (() -> Unit)? {
        if (Build.VERSION.SDK_INT < 31) return null
        val audio = context.getSystemService(AudioManager::class.java) ?: return null
        if (device != null && profile == BluetoothProfile.HEADSET) {
            try {
                startRecognition(context, device)?.let { return it }
            } catch (cancel: CancellationException) {
                throw cancel
            } catch (_: RuntimeException) {
                AppLog.w(TAG, "Headset recognition unavailable, trying Android audio routing")
            }
        }
        try {
            val selected = find(audio.availableCommunicationDevices, audio.communicationDevice?.id)
            if (selected == null || !audio.setCommunicationDevice(selected)) {
                AppLog.w(TAG, "No matching communication route for headset profile=$profile")
                return null
            }
            AppLog.i(TAG, "Requested headset communication route type=${selected.type}")
        } catch (_: RuntimeException) {
            AppLog.w(TAG, "Headset route unavailable")
            return null
        }
        return {
            try {
                audio.clearCommunicationDevice()
            } catch (_: RuntimeException) {
                AppLog.w(TAG, "Could not release headset route")
            }
        }
    }

    @RequiresApi(31)
    private suspend fun startRecognition(
        context: Context,
        source: BluetoothDevice,
    ): (() -> Unit)? {
        if (context.checkSelfPermission(Manifest.permission.BLUETOOTH_CONNECT) != PackageManager.PERMISSION_GRANTED) return null
        val adapter = context.getSystemService(BluetoothManager::class.java)?.adapter ?: return null
        val ready = CompletableDeferred<Unit>()
        var headset: BluetoothHeadset? = null

        fun close(proxy: BluetoothProfile) {
            runCatching { adapter.closeProfileProxy(BluetoothProfile.HEADSET, proxy) }
                .onFailure { AppLog.w(TAG, "Could not release headset profile") }
        }
        val listener =
            object : BluetoothProfile.ServiceListener {
                override fun onServiceConnected(
                    profile: Int,
                    proxy: BluetoothProfile,
                ) {
                    if (ready.isCompleted) {
                        close(proxy)
                        return
                    }
                    headset = proxy as BluetoothHeadset
                    ready.complete(Unit)
                }

                override fun onServiceDisconnected(profile: Int) {
                    headset = null
                    ready.complete(Unit)
                }
            }
        var started = false
        try {
            if (!adapter.getProfileProxy(context, listener, BluetoothProfile.HEADSET)) return null
            withTimeoutOrNull(1_200L) { ready.await() } ?: return null
            val proxy = headset ?: return null
            if (!proxy.startVoiceRecognition(source)) return null
            started = true
            AppLog.i(TAG, "Acknowledged headset voice command")
            return {
                runCatching { proxy.stopVoiceRecognition(source) }
                    .onFailure { AppLog.w(TAG, "Could not stop headset voice recognition") }
                close(proxy)
            }
        } finally {
            ready.cancel()
            if (!started) headset?.let(::close)
        }
    }

    companion object {
        private const val TAG = "FreefallHeadset"

        fun from(intent: Intent): HeadsetRequest? {
            if (Build.VERSION.SDK_INT < 31) return null
            if (intent.action == RecognizerIntent.ACTION_VOICE_SEARCH_HANDS_FREE) return HeadsetRequest(null, 0)
            if (intent.action != Intent.ACTION_VOICE_COMMAND) return null
            // Android 17 identifies the headset that sent the command.
            if (Build.VERSION.SDK_INT < 37) return HeadsetRequest(null, 0)
            val device = intent.getParcelableExtra(BluetoothDevice.EXTRA_DEVICE, BluetoothDevice::class.java)
            return HeadsetRequest(device?.address, intent.getIntExtra(BluetoothProfile.EXTRA_PROFILE, 0), device)
        }
    }
}
