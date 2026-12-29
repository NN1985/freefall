package io.github.colonelpanic8.freefall.data

import android.util.Log
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale

enum class LogLevel {
    DEBUG,
    INFO,
    WARNING,
}

data class LogEntry(
    val id: Long,
    val atMillis: Long,
    val level: LogLevel,
    val tag: String,
    val message: String,
)

/** Keeps the newest entries in memory. Nothing is written to storage. */
class LogBuffer(
    private val limit: Int = 1_000,
    private val now: () -> Long = System::currentTimeMillis,
) {
    private val mutable = MutableStateFlow<List<LogEntry>>(emptyList())
    val entries: StateFlow<List<LogEntry>> = mutable.asStateFlow()

    fun add(
        level: LogLevel,
        tag: String,
        message: String,
    ) {
        val text = if (message.length > MAX_MESSAGE) message.take(MAX_MESSAGE) + "…" else message
        mutable.update { current ->
            val entry = LogEntry((current.lastOrNull()?.id ?: 0L) + 1, now(), level, tag, text)
            (if (current.size >= limit) current.drop(current.size - limit + 1) else current) + entry
        }
    }

    fun clear() {
        mutable.value = emptyList()
    }

    private companion object {
        const val MAX_MESSAGE = 500
    }
}

/**
 * Records events for the in-app log and logcat. Only for the main process: Shizuku runs its services elsewhere.
 * Never pass typed text, prompts, replies, tokens or notification contents.
 */
object AppLog {
    private val buffer = LogBuffer()
    val entries: StateFlow<List<LogEntry>> = buffer.entries

    fun add(
        level: LogLevel,
        tag: String,
        message: String,
    ) = when (level) {
        LogLevel.DEBUG -> d(tag, message)
        LogLevel.INFO -> i(tag, message)
        LogLevel.WARNING -> w(tag, message)
    }

    fun d(
        tag: String,
        message: String,
    ) {
        Log.d(tag, message)
        buffer.add(LogLevel.DEBUG, tag, message)
    }

    fun i(
        tag: String,
        message: String,
    ) {
        Log.i(tag, message)
        buffer.add(LogLevel.INFO, tag, message)
    }

    fun w(
        tag: String,
        message: String,
        error: Throwable? = null,
    ) {
        Log.w(tag, message, error)
        buffer.add(LogLevel.WARNING, tag, if (error == null) message else "$message (${error.javaClass.simpleName})")
    }

    fun clear() = buffer.clear()
}

internal fun formatLog(
    entries: List<LogEntry>,
    header: String,
    limit: Int = MAX_SHARED_CHARACTERS,
): String {
    val time = SimpleDateFormat("HH:mm:ss.SSS", Locale.US)
    val lines =
        entries.map {
            "${time.format(Date(it.atMillis))} ${it.level.name.first()} ${it.tag.removePrefix("Freefall")}: ${it.message}"
        }
    // Keep the newest lines, because Android rejects very large shares.
    var size = 0
    val kept = lines.takeLastWhile { line -> (size + line.length + 1 <= limit).also { size += line.length + 1 } }
    return (listOf(header) + kept).joinToString("\n")
}

private const val MAX_SHARED_CHARACTERS = 200_000
