package io.github.colonelpanic8.freefall.ui

import android.content.ActivityNotFoundException
import android.content.Context
import android.content.Intent
import android.os.Build
import android.widget.Toast
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import io.github.colonelpanic8.freefall.BuildConfig
import io.github.colonelpanic8.freefall.data.AppLog
import io.github.colonelpanic8.freefall.data.LogLevel
import io.github.colonelpanic8.freefall.data.formatLog
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale

@Composable
internal fun LogPage(
    onBack: () -> Unit,
    onDone: () -> Unit,
) {
    val context = LocalContext.current
    val colors = MaterialTheme.colorScheme
    val entries by AppLog.entries.collectAsStateWithLifecycle()
    var filter by rememberSaveable { mutableStateOf(LogLevel.DEBUG.name) }
    val shown = remember(entries, filter) { entries.filter { it.level >= LogLevel.valueOf(filter) }.asReversed() }
    val time = remember { SimpleDateFormat("HH:mm:ss.SSS", Locale.US) }

    fun text() = formatLog(shown.asReversed(), logHeader())

    Column(
        modifier = Modifier.fillMaxWidth().padding(horizontal = 20.dp).padding(bottom = 24.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            TextButton(onClick = onBack) { Text("‹ Settings") }
            Text("Log", style = MaterialTheme.typography.titleLarge, modifier = Modifier.weight(1f))
            TextButton(onClick = onDone) { Text("Done") }
        }
        Text(
            "Newest first. Kept until Freefall closes. Typed text, replies and notifications are left out.",
            style = MaterialTheme.typography.bodyMedium,
            color = colors.onSurfaceVariant,
        )
        SegmentedRow(
            options = listOf(LogLevel.DEBUG.name to "Everything", LogLevel.INFO.name to "Main events", LogLevel.WARNING.name to "Problems"),
            selected = filter,
            onSelect = { filter = it },
        )
        Row(horizontalArrangement = Arrangement.spacedBy(4.dp)) {
            TextButton(enabled = shown.isNotEmpty(), onClick = { copyText(context, text(), "log") }) { Text("Copy") }
            TextButton(enabled = shown.isNotEmpty(), onClick = { context.shareLog(text()) }) { Text("Share") }
            TextButton(enabled = entries.isNotEmpty(), onClick = AppLog::clear) { Text("Clear") }
        }
        if (shown.isEmpty()) {
            Text("Nothing logged yet.", style = MaterialTheme.typography.bodyMedium, color = colors.onSurfaceVariant)
        }
        SelectionContainer {
            LazyColumn(
                modifier = Modifier.fillMaxWidth().heightIn(max = 560.dp),
                verticalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                items(shown, key = { it.id }) { entry ->
                    Text(
                        text = "${time.format(Date(entry.atMillis))}  ${entry.message}",
                        style = ActionLogTextStyle,
                        color =
                            when (entry.level) {
                                LogLevel.DEBUG -> colors.onSurfaceVariant
                                LogLevel.INFO -> colors.onSurface
                                LogLevel.WARNING -> colors.error
                            },
                    )
                }
            }
        }
    }
}

private fun logHeader() =
    "Freefall ${BuildConfig.VERSION_NAME}, Android ${Build.VERSION.RELEASE} (API ${Build.VERSION.SDK_INT}), " +
        "${Build.MANUFACTURER} ${Build.MODEL}"

private fun Context.shareLog(text: String) {
    val send =
        Intent(Intent.ACTION_SEND)
            .setType("text/plain")
            .putExtra(Intent.EXTRA_SUBJECT, "Freefall log")
            .putExtra(Intent.EXTRA_TEXT, text)
    try {
        startActivity(Intent.createChooser(send, "Share log"))
    } catch (_: ActivityNotFoundException) {
        Toast.makeText(this, "No app can share this log. Use Copy instead.", Toast.LENGTH_LONG).show()
    }
}
