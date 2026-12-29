package io.github.colonelpanic8.freefall.tv

import android.annotation.SuppressLint
import io.github.colonelpanic8.freefall.auth.awaitResponse
import io.github.colonelpanic8.freefall.auth.str
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withTimeoutOrNull
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.add
import kotlinx.serialization.json.booleanOrNull
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.put
import kotlinx.serialization.json.putJsonArray
import kotlinx.serialization.json.putJsonObject
import okhttp3.HttpUrl.Companion.toHttpUrl
import okhttp3.HttpUrl.Companion.toHttpUrlOrNull
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.Response
import okhttp3.WebSocket
import okhttp3.WebSocketListener
import java.io.Closeable
import java.io.IOException
import java.security.MessageDigest
import java.security.cert.CertificateException
import java.security.cert.X509Certificate
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicLong
import javax.net.ssl.SSLContext
import javax.net.ssl.X509TrustManager

/**
 * LG's SSAP control protocol. Commands, pointer input and screenshots all come from one HTTPS origin
 * whose self-signed certificate is recorded during pairing and required on every later connection.
 */
internal class SsapClient(
    private val address: String,
    private val clientKey: String?,
    certSha256: String?,
    port: Int = 3001,
    private val replyTimeoutMillis: Long = 8_000L,
) : Closeable {
    private val trust = PinnedCertificate(certSha256)
    private val origin = "https://$address:$port/".toHttpUrl()
    private val http =
        OkHttpClient
            .Builder()
            .sslSocketFactory(
                SSLContext.getInstance("TLS").apply { init(null, arrayOf(trust), null) }.socketFactory,
                trust,
            )
            // TVs present a certificate without their address. The pinned certificate identifies them.
            .hostnameVerifier { _, _ -> true }
            .followRedirects(false)
            .followSslRedirects(false)
            .connectTimeout(3, TimeUnit.SECONDS)
            .readTimeout(5, TimeUnit.SECONDS)
            .build()
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    private val linking = Mutex()
    private var link: Link? = null

    @Volatile private var pointer: TvSocket? = null

    @Volatile private var closed = false

    /** Connects with the saved key. Never shows a pairing prompt on the TV. */
    suspend fun connect() {
        link()
    }

    /** Shows LG's pairing prompt and waits for someone to accept it on the TV. */
    suspend fun pair(
        target: DiscoveredTv,
        onWaiting: (secondsLeft: Int) -> Unit,
    ): PairedTv {
        val socket = open(origin.toString())
        val key =
            coroutineScope {
                val countdown =
                    launch(start = CoroutineStart.LAZY) {
                        for (left in PAIRING_SECONDS downTo 1) {
                            onWaiting(left)
                            delay(1_000)
                        }
                    }
                try {
                    withTimeoutOrNull(PAIRING_SECONDS * 1_000L) { register(socket, key = null) { countdown.start() } }
                } catch (error: Throwable) {
                    socket.close()
                    throw error
                } finally {
                    countdown.cancel()
                }
            }
        if (key == null) {
            socket.close()
            throw TvRejected("Nobody accepted the prompt on the TV. Try again when you can see it.")
        }
        linking.withLock { link = Link(socket) }
        val name =
            target.name.takeUnless { it.startsWith(UNNAMED) }
                ?: runCatching { request("ssap://system/getSystemInfo").str("modelName") }.getOrNull()?.let(::tvDisplayName)
                ?: target.name
        return PairedTv(target.id, name, target.address, key, checkNotNull(trust.observed))
    }

    /**
     * Returns the reply payload. Only a [repeatable] request is sent again after the connection drops,
     * because the TV may already have acted on the first copy.
     */
    suspend fun request(
        uri: String,
        payload: JsonObject = JsonObject(emptyMap()),
        repeatable: Boolean = false,
    ): JsonObject {
        try {
            return link().request(uri, payload)
        } catch (error: TvConnectionLost) {
            if (error is TvOff || (error.sent && !repeatable)) throw error
        }
        return link().request(uri, payload)
    }

    suspend fun pointer(frame: String) {
        repeat(2) {
            val socket = pointerSocket()
            if (socket.send(frame)) return
            // Drop the stale handle immediately so the retry opens a fresh pointer socket.
            if (pointer === socket) pointer = null
            socket.close()
        }
        throw TvConnectionLost("The TV closed its pointer connection.")
    }

    /** Sends only if the pointer is already connected, to release a held button without reconnecting. */
    fun pointerIfOpen(frame: String) {
        pointer?.send(frame)
    }

    suspend fun screenshot(): ByteArray {
        val uri = request("ssap://tv/executeOneShot", repeatable = true).str("imageUri").orEmpty()
        val url = uri.toHttpUrlOrNull()
        if (url == null || !url.isHttps || url.host != origin.host) throw TvRejected("The TV returned no screenshot.")
        return http.newCall(Request.Builder().url(url).build()).awaitResponse { response ->
            if (!response.isSuccessful) throw TvRejected("The TV refused its screenshot (HTTP ${response.code}).")
            response.body.bytes()
        }
    }

    override fun close() {
        closed = true
        pointer?.close()
        link?.socket?.close()
        scope.cancel()
        http.dispatcher.executorService.shutdown()
        http.connectionPool.evictAll()
    }

    private suspend fun link(): Link =
        linking.withLock {
            link?.takeUnless { it.socket.ended }?.let { return it }
            val key = checkNotNull(clientKey) { "This TV is not paired." }
            val socket = open(origin.toString())
            try {
                withTimeoutOrNull(CONNECT_MILLIS) {
                    register(socket, key) { throw TvRejected("The TV no longer recognizes this phone. Forget it and pair again.") }
                } ?: throw TvConnectionLost("The TV did not answer. Check it and try again.")
            } catch (error: Throwable) {
                socket.close()
                throw error
            }
            Link(socket).also { link = it }
        }

    private suspend fun pointerSocket(): TvSocket {
        pointer?.takeUnless { it.ended }?.let { return it }
        val path = request("ssap://com.webos.service.networkinput/getPointerInputSocket", repeatable = true).str("socketPath").orEmpty()
        val url = path.replaceFirst("wss://", "https://").toHttpUrlOrNull()
        if (url == null || !url.isHttps || url.host != origin.host) throw TvRejected("The TV offered no pointer connection.")
        return open(url.toString()).also { pointer = it }
    }

    private suspend fun open(url: String): TvSocket {
        if (closed) throw TvConnectionLost("The TV session has ended.")
        val socket = TvSocket()
        socket.start(http, Request.Builder().url(url).build())
        try {
            withTimeoutOrNull(CONNECT_MILLIS) { socket.opened.await() } ?: throw TvOff()
        } catch (error: Throwable) {
            socket.close()
            trust.mismatch?.let { throw TvRejected(it) }
            throw error
        }
        return socket
    }

    private suspend fun register(
        socket: TvSocket,
        key: String?,
        onPrompt: () -> Unit,
    ): String {
        // If the TV already hung up, reading its messages throws the reason, such as standby.
        socket.send(registration(key))
        for (message in socket.messages) {
            val reply = parse(message) ?: continue
            when (reply.str("type")) {
                "registered" -> {
                    return reply.payload().str("client-key")?.takeIf { it.isNotEmpty() } ?: key
                        ?: throw TvRejected("The TV returned no pairing key.")
                }

                "response" -> {
                    if (reply.payload().str("pairingType") == "PROMPT") onPrompt()
                }

                "error" -> {
                    throw TvRejected("The TV refused the connection: ${reply.str("error") ?: "no reason given"}.")
                }
            }
        }
        throw TvConnectionLost("The TV closed the connection.")
    }

    private inner class Link(
        val socket: TvSocket,
    ) {
        private val pending = ConcurrentHashMap<String, CompletableDeferred<JsonObject>>()

        init {
            scope.launch {
                val failure =
                    runCatching {
                        for (message in socket.messages) {
                            val reply = parse(message) ?: continue
                            reply.str("id")?.let(pending::remove)?.complete(reply)
                        }
                    }.exceptionOrNull()
                pending.values.forEach { it.completeExceptionally(lost(failure)) }
            }
        }

        suspend fun request(
            uri: String,
            payload: JsonObject,
        ): JsonObject {
            val id = "r_${ids.incrementAndGet()}"
            val answer = CompletableDeferred<JsonObject>()
            pending[id] = answer
            try {
                val message =
                    buildJsonObject {
                        put("type", "request")
                        put("id", id)
                        put("uri", uri)
                        put("payload", payload)
                    }
                if (!socket.send(message.toString())) throw TvConnectionLost("The TV closed the connection.")
                val reply =
                    withTimeoutOrNull(replyTimeoutMillis) { answer.await() }
                        ?: throw TvConnectionLost("The TV did not answer in time.", sent = true)
                val body = reply.payload()
                if (reply.str("type") == "error" || (body["returnValue"] as? JsonPrimitive)?.booleanOrNull == false) {
                    throw TvRejected(body.str("errorText") ?: reply.str("error") ?: "The TV refused the request.")
                }
                return body
            } finally {
                pending.remove(id)
            }
        }

        private fun lost(cause: Throwable?) = cause as? TvOff ?: TvConnectionLost("The TV closed the connection.", sent = true)
    }

    private class TvSocket : WebSocketListener() {
        val opened = CompletableDeferred<Unit>()
        val messages = Channel<String>(Channel.UNLIMITED)
        private lateinit var socket: WebSocket

        @Volatile var ended = false
            private set

        fun start(
            http: OkHttpClient,
            request: Request,
        ) {
            socket = http.newWebSocket(request, this)
        }

        fun send(text: String): Boolean = !ended && socket.send(text)

        fun close() {
            if (!opened.isCompleted || !socket.close(NORMAL_CLOSE, null)) socket.cancel()
            end(null)
        }

        private fun end(error: IOException?) {
            ended = true
            opened.completeExceptionally(error ?: TvConnectionLost("The TV closed the connection."))
            messages.close(error)
        }

        override fun onOpen(
            webSocket: WebSocket,
            response: Response,
        ) {
            opened.complete(Unit)
        }

        override fun onMessage(
            webSocket: WebSocket,
            text: String,
        ) {
            messages.trySend(text)
        }

        override fun onClosing(
            webSocket: WebSocket,
            code: Int,
            reason: String,
        ) {
            end(if (code == STANDBY_CLOSE) TvOff() else TvConnectionLost("The TV closed the connection."))
            webSocket.close(NORMAL_CLOSE, null)
        }

        override fun onFailure(
            webSocket: WebSocket,
            t: Throwable,
            response: Response?,
        ) = end(if (opened.isCompleted) TvConnectionLost("The connection to the TV dropped.") else TvOff())
    }

    private companion object {
        const val PAIRING_SECONDS = 60
        const val CONNECT_MILLIS = 5_000L
        const val NORMAL_CLOSE = 1000

        /** In standby the TV accepts the connection and then closes it with this code. */
        const val STANDBY_CLOSE = 1008
        val ids = AtomicLong()

        fun parse(message: String): JsonObject? = runCatching { Json.parseToJsonElement(message).jsonObject }.getOrNull()

        val PERMISSIONS =
            listOf(
                "LAUNCH",
                "CONTROL_AUDIO",
                "CONTROL_DISPLAY",
                "CONTROL_INPUT_JOYSTICK",
                "CONTROL_INPUT_MEDIA_RECORDING",
                "CONTROL_INPUT_MEDIA_PLAYBACK",
                "CONTROL_INPUT_TV",
                "CONTROL_INPUT_TEXT",
                "CONTROL_MOUSE_AND_KEYBOARD",
                "CONTROL_POWER",
                "READ_APP_STATUS",
                "READ_INSTALLED_APPS",
                "READ_POWER_STATE",
                "WRITE_NOTIFICATION_TOAST",
            )

        fun registration(key: String?): String =
            buildJsonObject {
                put("type", "register")
                put("id", "register")
                putJsonObject("payload") {
                    put("forcePairing", false)
                    put("pairingType", "PROMPT")
                    key?.let { put("client-key", it) }
                    putJsonObject("manifest") {
                        put("manifestVersion", 1)
                        put("appVersion", "1.0")
                        putJsonArray("permissions") { PERMISSIONS.forEach { add(it) } }
                    }
                }
            }.toString()
    }
}

internal const val UNNAMED = "LG TV ("

/** Trusts whichever certificate the TV shows while pairing, and only that one afterwards. */
@SuppressLint("CustomX509TrustManager")
private class PinnedCertificate(
    private val expected: String?,
) : X509TrustManager {
    @Volatile var observed: String? = null
        private set

    @Volatile var mismatch: String? = null
        private set

    override fun checkServerTrusted(
        chain: Array<out X509Certificate>,
        authType: String,
    ) {
        val actual = MessageDigest.getInstance("SHA-256").digest(chain.first().encoded).joinToString("") { "%02x".format(it) }
        // One client keeps the first certificate it saw, so a pairing cannot switch TVs midway.
        val required = expected ?: observed
        if (required != null && required != actual) {
            mismatch = "The TV's identity changed. If you reset it, forget it here and pair again."
            throw CertificateException(mismatch)
        }
        observed = actual
    }

    override fun checkClientTrusted(
        chain: Array<out X509Certificate>,
        authType: String,
    ): Unit = throw CertificateException("Client certificates are not used.")

    override fun getAcceptedIssuers(): Array<X509Certificate> = emptyArray()
}
