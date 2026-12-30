package io.github.colonelpanic8.freefall.watch

import kotlinx.serialization.Serializable
import kotlinx.serialization.json.Json

/** What the watch and phone apps exchange over the Wear OS Data Layer. */
object WatchLink {
    /** Advertised by the phone app in `res/values/wear.xml`. */
    const val PHONE_CAPABILITY = "freefall_phone"

    /** Watch to phone: a [WatchCommand]. */
    const val COMMAND = "/freefall/command"

    /** Watch to phone: a channel of microphone audio as 16-bit little-endian mono PCM. */
    const val AUDIO = "/freefall/audio"

    /** Phone to watch: a [WatchSession]. */
    const val SESSION = "/freefall/session"

    /** Phone to watch: a JPEG of the screen Skydive is using. Answers [WatchCommand.Action.FRAME]. */
    const val FRAME = "/freefall/frame"

    const val SAMPLE_RATE = 16_000

    /** The Data Layer rejects messages over 100 KB. */
    const val MAX_FRAME_BYTES = 95_000

    @PublishedApi
    internal val json =
        Json {
            ignoreUnknownKeys = true
            coerceInputValues = true
        }

    inline fun <reified T> encode(value: T): ByteArray = json.encodeToString(value).toByteArray()

    /** Returns null for a message from an incompatible version of the other app. */
    inline fun <reified T> decode(data: ByteArray): T? =
        try {
            json.decodeFromString<T>(data.decodeToString())
        } catch (_: IllegalArgumentException) {
            null
        }
}

@Serializable
data class WatchCommand(
    val action: Action,
    /** For [Action.START]: whether the watch will read replies aloud. */
    val spoken: Boolean = false,
) {
    enum class Action {
        /** Report the current session without changing it. */
        SYNC,
        START,
        INTERRUPT,
        END,
        FRAME,
    }
}

@Serializable
data class WatchSession(
    val phase: Phase = Phase.IDLE,
    /** What Freefall is doing, when [phase] alone does not say enough. */
    val status: String? = null,
    val reply: String? = null,
    /** Changes with every new reply, including one that repeats the previous text. */
    val replyId: Long = 0L,
    /** Why the last request failed or the session stopped. */
    val problem: String? = null,
    /** Whether this session hears the watch. A session started on the phone uses the phone's microphone. */
    val hearsWatch: Boolean = false,
    val canInterrupt: Boolean = false,
    /** Whether [WatchCommand.Action.FRAME] can show this session's screen. */
    val hasScreen: Boolean = false,
) {
    val active get() = phase != Phase.IDLE

    enum class Phase {
        IDLE,
        CONNECTING,
        LISTENING,
        WORKING,
    }
}
