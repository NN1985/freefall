package io.github.colonelpanic8.freefall.control

import android.annotation.SuppressLint
import android.content.Context
import android.content.pm.PackageManager
import android.os.Build
import android.os.ParcelFileDescriptor
import io.github.colonelpanic8.freefall.data.AppLog
import moe.shizuku.server.IShizukuService
import okhttp3.Interceptor
import okhttp3.Response
import rikka.shizuku.Shizuku
import java.io.File
import java.io.IOException
import java.io.InputStream
import java.security.MessageDigest
import java.util.concurrent.ExecutionException
import java.util.concurrent.FutureTask
import java.util.concurrent.TimeUnit
import java.util.concurrent.TimeoutException
import kotlin.concurrent.thread

class PortalIdentityException(
    message: String,
) : IOException(message)

/**
 * Confirms that Portal owns the other end of each connection before OkHttp writes the request to it.
 *
 * Any app can listen on Portal's port while Portal is stopped, and Portal's protocol cannot prove who is answering.
 * Checking the open connection rather than the port leaves no gap in which the listener could change.
 */
class PortalIdentity internal constructor(
    private val portalUid: () -> Int?,
    private val socketTable: () -> String?,
) : Interceptor {
    constructor(context: Context) : this(
        portalUid = { installedPortalUid(context.applicationContext.packageManager) },
        socketTable = ::readSocketTable,
    )

    override fun intercept(chain: Interceptor.Chain): Response {
        val socket = checkNotNull(chain.connection()).socket()
        val expected = portalUid() ?: throw PortalIdentityException(NOT_INSTALLED)
        repeat(ATTEMPTS) { attempt ->
            // The kernel names no owner until the server accepts the connection.
            if (attempt > 0) Thread.sleep(RETRY_MILLIS)
            val table = socketTable() ?: throw PortalIdentityException(SHIZUKU_REQUIRED)
            when (peerUid(table, clientPort = socket.localPort, serverPort = socket.port)) {
                expected -> return chain.proceed(chain.request())
                null -> Unit
                else -> throw PortalIdentityException("Another app is using port ${socket.port}. Freefall did not send Portal's token.")
            }
        }
        throw PortalIdentityException(UNCONFIRMED)
    }

    internal companion object {
        const val NOT_INSTALLED = "Install the official Mobilerun Portal app to use Portal."
        const val SHIZUKU_REQUIRED = "Start Shizuku and allow Freefall so it can confirm that Portal is the app receiving its token."
        const val UNCONFIRMED = "Freefall could not confirm that Portal is answering, so it did not send the token."

        const val ANDROID_10 = "Portal is unavailable on Android 10 because Freefall cannot confirm which app receives its token."

        private const val TAG = "FreefallPortal"
        private const val PORTAL_PACKAGE = "com.mobilerun.portal"
        private const val PORTAL_CERTIFICATE_SHA256 = "f425a9af490803f5e10512c4cc47b9bedefa802b04ba8712a39a001efa033406"
        private const val ATTEMPTS = 5
        private const val RETRY_MILLIS = 40L
        private const val LOOKUP_TIMEOUT_MILLIS = 1_000L
        private const val MAX_TABLE_BYTES = 4 * 1024 * 1024
        private const val ESTABLISHED = "01"
        private val LOOPBACK = setOf("0100007F", "0000000000000000FFFF00000100007F")
        private val TABLES = listOf("/proc/net/tcp", "/proc/net/tcp6")

        /** Finds the UID holding the server end of a loopback connection in `/proc/net/tcp` and `tcp6` output. */
        fun peerUid(
            table: String,
            clientPort: Int,
            serverPort: Int,
        ): Int? =
            table
                .lineSequence()
                .map { it.trim().split(WHITESPACE) }
                .filter { it.size >= 10 && it[3] == ESTABLISHED && it[9] != "0" }
                .filter { isLoopback(it[1], serverPort) && isLoopback(it[2], clientPort) }
                .map { it[7].toIntOrNull() }
                .distinct()
                .singleOrNull()

        private val WHITESPACE = Regex("\\s+")

        private fun isLoopback(
            endpoint: String,
            port: Int,
        ) = endpoint.substringBefore(':') in LOOPBACK && endpoint.substringAfter(':').toIntOrNull(16) == port

        private fun installedPortalUid(packages: PackageManager): Int? =
            try {
                packages.getApplicationInfo(PORTAL_PACKAGE, 0).uid.takeIf { signedByPortal(packages) }
            } catch (_: PackageManager.NameNotFoundException) {
                null
            }

        private fun signedByPortal(packages: PackageManager): Boolean {
            if (Build.VERSION.SDK_INT >= 28) {
                val certificate =
                    PORTAL_CERTIFICATE_SHA256
                        .chunked(2)
                        .map { it.toInt(16).toByte() }
                        .toByteArray()
                return packages.hasSigningCertificate(PORTAL_PACKAGE, certificate, PackageManager.CERT_INPUT_SHA256)
            }
            @Suppress("DEPRECATION")
            @SuppressLint("PackageManagerGetSignatures")
            val signatures = packages.getPackageInfo(PORTAL_PACKAGE, PackageManager.GET_SIGNATURES).signatures
            val digest =
                signatures?.singleOrNull()?.let { MessageDigest.getInstance("SHA-256").digest(it.toByteArray()) } ?: return false
            return digest.joinToString("") { "%02x".format(it) } == PORTAL_CERTIFICATE_SHA256
        }

        /** Null when Shizuku is needed but unavailable. Android 10 and later hide the table from apps, and Freefall uses Shizuku from 11. */
        private fun readSocketTable(): String? {
            if (Build.VERSION.SDK_INT == 29) throw PortalIdentityException(ANDROID_10)
            val lookup =
                FutureTask {
                    if (Build.VERSION.SDK_INT < 29) {
                        TABLES.map(::File).filter(File::canRead).joinToString("\n") { it.inputStream().use(::readTable) }
                    } else {
                        shizukuSocketTable()
                    }
                }
            thread(isDaemon = true, name = "portal-identity") { lookup.run() }
            return try {
                lookup.get(LOOKUP_TIMEOUT_MILLIS, TimeUnit.MILLISECONDS)
            } catch (error: ExecutionException) {
                AppLog.w(TAG, "Could not read the socket table", error.cause)
                throw PortalIdentityException(UNCONFIRMED)
            } catch (_: TimeoutException) {
                throw PortalIdentityException(UNCONFIRMED)
            }
        }

        @SuppressLint("NewApi")
        private fun shizukuSocketTable(): String? {
            if (!Shizuku.pingBinder() || Shizuku.isPreV11()) return null
            if (Shizuku.checkSelfPermission() != PackageManager.PERMISSION_GRANTED) return null
            val command = (listOf("/system/bin/cat") + TABLES).toTypedArray()
            val process = IShizukuService.Stub.asInterface(Shizuku.getBinder()).newProcess(command, null, null)
            return try {
                ParcelFileDescriptor.AutoCloseInputStream(process.inputStream).use(::readTable)
            } finally {
                process.destroy()
            }
        }

        private fun readTable(input: InputStream): String {
            val bytes = input.readBytes()
            check(bytes.size <= MAX_TABLE_BYTES) { "Socket table exceeds the byte limit" }
            return bytes.toString(Charsets.US_ASCII)
        }
    }
}
