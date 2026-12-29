@file:OptIn(ExperimentalMaterial3Api::class)

package io.github.colonelpanic8.freefall.ui

import android.Manifest
import android.content.ActivityNotFoundException
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.provider.Settings
import android.widget.Toast
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.annotation.RequiresApi
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.OutlinedTextFieldDefaults
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.input.KeyboardCapitalization
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.unit.dp
import androidx.core.net.toUri
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LifecycleEventEffect
import io.github.colonelpanic8.freefall.auth.ChatGptAccount
import io.github.colonelpanic8.freefall.control.ScreenControlStatus
import io.github.colonelpanic8.freefall.control.ScreenRouteStatus
import io.github.colonelpanic8.freefall.data.FreefallSettings
import io.github.colonelpanic8.freefall.data.OverlayRestMode
import io.github.colonelpanic8.freefall.data.SettingsSnapshot
import io.github.colonelpanic8.freefall.data.ThemeMode
import io.github.colonelpanic8.freefall.data.TtsMode
import io.github.colonelpanic8.freefall.tv.PairedTv
import io.github.colonelpanic8.freefall.tv.TvSetupState

internal fun Context.openOverlayPermissionSettings() {
    try {
        startActivity(Intent(Settings.ACTION_MANAGE_OVERLAY_PERMISSION, "package:$packageName".toUri()))
    } catch (_: ActivityNotFoundException) {
        Toast.makeText(this, "Allow Freefall to display over other apps in Android settings.", Toast.LENGTH_LONG).show()
    }
}

internal fun Context.openAssistantSettings() {
    try {
        startActivity(Intent(Settings.ACTION_VOICE_INPUT_SETTINGS))
    } catch (_: ActivityNotFoundException) {
        try {
            startActivity(Intent(Settings.ACTION_MANAGE_DEFAULT_APPS_SETTINGS))
        } catch (_: ActivityNotFoundException) {
            Toast.makeText(this, "Open Android Settings → Apps → Default apps → Digital assistant app.", Toast.LENGTH_LONG).show()
        }
    }
}

internal fun Context.openNotificationListenerSettings() {
    try {
        startActivity(Intent(Settings.ACTION_NOTIFICATION_LISTENER_SETTINGS))
    } catch (_: ActivityNotFoundException) {
        Toast.makeText(this, "Open Android Settings → Notifications → Notification read, reply & control.", Toast.LENGTH_LONG).show()
    }
}

internal fun Context.openBatteryOptimizationSettings() {
    try {
        startActivity(Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS))
    } catch (_: ActivityNotFoundException) {
        try {
            startActivity(Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS, "package:$packageName".toUri()))
        } catch (_: ActivityNotFoundException) {
            Toast.makeText(this, "Set Freefall battery usage to Unrestricted in Android Settings.", Toast.LENGTH_LONG).show()
        }
    }
}

internal enum class SettingsPage {
    MAIN,
    VOICE_ASSISTANT,
    LOG,
}

@Composable
internal fun SettingsSheet(
    settings: SettingsSnapshot,
    account: ChatGptAccount?,
    screenControl: ScreenControlStatus,
    canDrawOverlay: Boolean,
    canReadNotifications: Boolean,
    ignoringBatteryOptimizations: Boolean,
    shizukuSupported: Boolean,
    virtualDisplaySupported: Boolean,
    onDismiss: () -> Unit,
    onEffortChange: (String) -> Unit,
    onCustomInstructionsChange: (String) -> Unit,
    onPreferredRouteChange: (String) -> Unit,
    onVirtualDisplayChange: (Boolean) -> Unit,
    onAssistantHandsFreeChange: (Boolean) -> Unit,
    onAllowLockedChange: (Boolean) -> Unit,
    onNotificationSummaryChange: (Boolean) -> Unit,
    onRequestMicrophone: () -> Unit,
    microphoneGranted: Boolean,
    defaultAssistant: Boolean,
    onTtsModeChange: (TtsMode) -> Unit,
    onAssistantRetriggerInterruptChange: (Boolean) -> Unit,
    onRequestShizuku: () -> Unit,
    onOpenShizuku: () -> Unit,
    onRestartShizuku: () -> Unit,
    onRefreshRoutes: () -> Unit,
    onSavePortal: (Int, String) -> Unit,
    onFloatingPillChange: (Boolean) -> Unit,
    onRestModeChange: (OverlayRestMode) -> Unit,
    onTapFeedbackChange: (Boolean) -> Unit,
    onShowInkChange: (Boolean) -> Unit,
    onClearOnStopChange: (Boolean) -> Unit,
    onThemeModeChange: (ThemeMode) -> Unit,
    onSignOut: () -> Unit,
    tvs: List<PairedTv>,
    tvSetup: TvSetupState,
    tvActions: TvActions,
    initialPage: SettingsPage = SettingsPage.MAIN,
) {
    val context = LocalContext.current
    val sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true)
    var page by remember { mutableStateOf(initialPage) }
    var portalPortText by remember(settings.portalPort) { mutableStateOf(settings.portalPort.toString()) }
    var portalTokenText by remember { mutableStateOf("") }
    var showPortalEditor by remember { mutableStateOf(false) }

    ModalBottomSheet(
        onDismissRequest = onDismiss,
        sheetState = sheetState,
        containerColor = MaterialTheme.colorScheme.surface,
        tonalElevation = 0.dp,
    ) {
        if (page == SettingsPage.LOG) {
            LogPage(onBack = { page = SettingsPage.MAIN }, onDone = onDismiss)
            return@ModalBottomSheet
        }
        if (page == SettingsPage.VOICE_ASSISTANT) {
            VoiceAssistantSettingsPage(
                settings = settings,
                signedIn = account != null,
                screenControl = screenControl,
                defaultAssistant = defaultAssistant,
                microphoneGranted = microphoneGranted,
                onRequestShizuku = onRequestShizuku,
                onRequestMicrophone = onRequestMicrophone,
                onAllowLockedChange = onAllowLockedChange,
                onNotificationSummaryChange = onNotificationSummaryChange,
                canReadNotifications = canReadNotifications,
                ignoringBatteryOptimizations = ignoringBatteryOptimizations,
                virtualDisplaySupported = virtualDisplaySupported,
                onBack = { page = SettingsPage.MAIN },
                onDone = onDismiss,
                onAssistantHandsFreeChange = onAssistantHandsFreeChange,
                onTtsModeChange = onTtsModeChange,
                onAssistantRetriggerInterruptChange = onAssistantRetriggerInterruptChange,
            )
            return@ModalBottomSheet
        }

        Column(
            modifier =
                Modifier
                    .fillMaxWidth()
                    .verticalScroll(rememberScrollState())
                    .padding(horizontal = 20.dp)
                    .padding(bottom = 32.dp),
            verticalArrangement = Arrangement.spacedBy(16.dp),
        ) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.SpaceBetween,
            ) {
                Text("Settings", style = MaterialTheme.typography.titleLarge)
                TextButton(onClick = onDismiss) { Text("Done") }
            }

            // 1. Reasoning effort
            SectionLabel("REASONING EFFORT", trailing = "from the next session")
            SegmentedRow(
                options = FreefallSettings.EFFORTS.map { it to it },
                selected = settings.effort,
                onSelect = onEffortChange,
            )

            // 1b. Custom instructions
            SectionLabel("CUSTOM INSTRUCTIONS", trailing = "from the next session")
            CustomInstructionsField(saved = settings.customInstructions, onChange = onCustomInstructionsChange)

            // 2. Screen control
            SectionLabel("SCREEN CONTROL")
            val primaryBackend = settings.backends.firstOrNull() ?: "shizuku"
            SegmentedRow(
                options = listOf("shizuku" to "Shizuku first", "portal" to "Portal first"),
                selected = primaryBackend,
                onSelect = onPreferredRouteChange,
            )

            if (virtualDisplaySupported) {
                BorderedCard {
                    SettingSwitchRow(
                        title = "Virtual display (experimental)",
                        subtitle =
                            "Run your signed-in apps on an offscreen display using Shizuku. Locked use is controlled in Voice assistant.",
                        checked = settings.virtualDisplay,
                        onCheckedChange = onVirtualDisplayChange,
                    )
                }
            }

            // 2b. Voice Assistant (dedicated sub-page)
            SectionLabel("VOICE ASSISTANT")
            val assistantSummary =
                buildList {
                    if (virtualDisplaySupported && settings.assistantHandsFree) add("Hands-free virtual display")
                    if (settings.allowLockedAssistant) add("Allowed while locked")
                    if (canReadNotifications && settings.shareNotificationSummary) add("Notification summaries on")
                    if (isEmpty()) add("Gesture and speech settings")
                }.joinToString(" · ")
            BorderedCard(
                modifier = Modifier.clickable { page = SettingsPage.VOICE_ASSISTANT },
            ) {
                Row(
                    modifier = Modifier.fillMaxWidth().padding(vertical = 2.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                        Text("Voice assistant", style = MaterialTheme.typography.titleMedium)
                        Text(
                            assistantSummary,
                            style = MaterialTheme.typography.bodyMedium,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                    Text(
                        text = "Configure ›",
                        style = MaterialTheme.typography.labelLarge,
                        color = MaterialTheme.colorScheme.primary,
                    )
                }
            }

            BorderedCard {
                Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
                    screenControl.routes.forEachIndexed { index, route ->
                        if (index > 0) HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                        RouteStatusRow(route)
                    }
                    FlowRow(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                        verticalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        if (shizukuSupported) {
                            OutlinedButton(
                                onClick = onRequestShizuku,
                                modifier = Modifier.heightIn(min = 40.dp),
                                border = BorderStroke(1.dp, MaterialTheme.colorScheme.outlineVariant),
                            ) {
                                Text("Allow Shizuku", style = MaterialTheme.typography.labelLarge)
                            }
                            OutlinedButton(
                                onClick = onOpenShizuku,
                                modifier = Modifier.heightIn(min = 40.dp),
                                border = BorderStroke(1.dp, MaterialTheme.colorScheme.outlineVariant),
                            ) {
                                Text("Open Shizuku", style = MaterialTheme.typography.labelLarge)
                            }
                            OutlinedButton(
                                onClick = onRestartShizuku,
                                modifier = Modifier.heightIn(min = 40.dp),
                                border = BorderStroke(1.dp, MaterialTheme.colorScheme.outlineVariant),
                            ) {
                                Text("Restart", style = MaterialTheme.typography.labelLarge)
                            }
                        }
                        OutlinedButton(
                            onClick = { showPortalEditor = !showPortalEditor },
                            modifier = Modifier.heightIn(min = 40.dp),
                            border = BorderStroke(1.dp, MaterialTheme.colorScheme.outlineVariant),
                        ) {
                            Text("Portal", style = MaterialTheme.typography.labelLarge)
                        }
                    }

                    if (showPortalEditor) {
                        HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                        Text(
                            "Local Portal server (127.0.0.1)",
                            style = MaterialTheme.typography.labelMedium,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.spacedBy(8.dp),
                        ) {
                            OutlinedTextField(
                                value = portalPortText,
                                onValueChange = { portalPortText = it.filter(Char::isDigit).take(5) },
                                label = { Text("Port") },
                                singleLine = true,
                                keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Number),
                                modifier = Modifier.weight(0.35f),
                            )
                            OutlinedTextField(
                                value = portalTokenText,
                                onValueChange = { portalTokenText = it },
                                label = { Text(if (settings.hasPortalToken) "Replace token" else "Bearer token") },
                                singleLine = true,
                                visualTransformation = PasswordVisualTransformation(),
                                modifier = Modifier.weight(0.65f),
                            )
                        }
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.End,
                        ) {
                            TextButton(onClick = onRefreshRoutes) { Text("Test") }
                            Button(
                                onClick = {
                                    val port = portalPortText.toIntOrNull()?.coerceIn(1, 65535) ?: settings.portalPort
                                    onSavePortal(port, portalTokenText)
                                    portalTokenText = ""
                                    showPortalEditor = false
                                    onRefreshRoutes()
                                },
                                modifier = Modifier.heightIn(min = 40.dp),
                            ) {
                                Text("Save Portal")
                            }
                        }
                    }
                }
            }

            TvSettings(settings, tvs, tvSetup, tvActions)

            // 3. Overlay
            SectionLabel("SKYDIVE OVERLAY")
            BorderedCard {
                Column {
                    Row(
                        modifier = Modifier.fillMaxWidth().padding(vertical = 4.dp),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Column(Modifier.weight(1f)) {
                            Text("Display over other apps", style = MaterialTheme.typography.titleMedium)
                            Text(
                                if (canDrawOverlay) "Granted — drawings & HUD pill active" else "Needed for drawings and the HUD pill",
                                style = MaterialTheme.typography.bodyMedium,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                        }
                        if (!canDrawOverlay && Build.VERSION.SDK_INT >= 26) {
                            TextButton(onClick = { context.openOverlayPermissionSettings() }) { Text("Allow") }
                        } else {
                            LeadGlyph(LeadGlyphKind.FILLED, MaterialTheme.colorScheme.primary)
                        }
                    }
                    HorizontalDivider(Modifier.padding(vertical = 8.dp), color = MaterialTheme.colorScheme.outlineVariant)
                    SettingSwitchRow(
                        title = "Floating HUD pill",
                        subtitle = "Compact draggable controls over your app",
                        checked = settings.floatingPill,
                        onCheckedChange = onFloatingPillChange,
                    )
                    HorizontalDivider(Modifier.padding(vertical = 8.dp), color = MaterialTheme.colorScheme.outlineVariant)
                    Row(
                        modifier = Modifier.fillMaxWidth().padding(vertical = 4.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(12.dp),
                    ) {
                        Column(Modifier.weight(1f)) {
                            Text("Rest as", style = MaterialTheme.typography.titleMedium)
                            Text(
                                "How the pill idles after 4 seconds",
                                style = MaterialTheme.typography.bodyMedium,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                        }
                        Box(Modifier.fillMaxWidth(0.45f)) {
                            SegmentedRow(
                                options = listOf("BEAD" to "Bead", "PILL" to "Pill"),
                                selected = settings.restMode.name,
                                onSelect = { onRestModeChange(OverlayRestMode.valueOf(it)) },
                            )
                        }
                    }
                    HorizontalDivider(Modifier.padding(vertical = 8.dp), color = MaterialTheme.colorScheme.outlineVariant)
                    SettingSwitchRow(
                        title = "Show Skydive's taps",
                        subtitle = "Animated tap ripples and swipe trails",
                        checked = settings.tapFeedback,
                        onCheckedChange = onTapFeedbackChange,
                    )
                    HorizontalDivider(Modifier.padding(vertical = 8.dp), color = MaterialTheme.colorScheme.outlineVariant)
                    SettingSwitchRow(
                        title = "Show drawings",
                        subtitle = "Hide ink and callouts without clearing them",
                        checked = settings.showInk,
                        onCheckedChange = onShowInkChange,
                    )
                    HorizontalDivider(Modifier.padding(vertical = 8.dp), color = MaterialTheme.colorScheme.outlineVariant)
                    SettingSwitchRow(
                        title = "Clear drawings on stop",
                        subtitle = "Remove strokes when a session ends",
                        checked = settings.clearOnStop,
                        onCheckedChange = onClearOnStopChange,
                    )
                }
            }

            // 4. Appearance
            SectionLabel("APPEARANCE")
            SegmentedRow(
                options = listOf("SYSTEM" to "System", "LIGHT" to "Light", "DARK" to "Dark"),
                selected = settings.themeMode.name,
                onSelect = { onThemeModeChange(ThemeMode.valueOf(it)) },
            )

            SectionLabel("TROUBLESHOOTING")
            BorderedCard(modifier = Modifier.clickable { page = SettingsPage.LOG }) {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    Column(Modifier.weight(1f)) {
                        Text("Log", style = MaterialTheme.typography.titleMedium)
                        Text(
                            "Connection steps, actions and problems",
                            style = MaterialTheme.typography.bodyMedium,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                    Text("View ›", style = MaterialTheme.typography.labelLarge, color = MaterialTheme.colorScheme.primary)
                }
            }

            // 5. Account
            if (account != null) {
                SectionLabel("ACCOUNT")
                BorderedCard {
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.SpaceBetween,
                    ) {
                        Column(Modifier.weight(1f)) {
                            Text(account.description, style = MaterialTheme.typography.titleMedium)
                            Text(
                                "ChatGPT subscription · Skydive WebRTC",
                                style = MaterialTheme.typography.bodyMedium,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                        }
                        OutlinedButton(
                            onClick = onSignOut,
                            border = BorderStroke(1.dp, MaterialTheme.colorScheme.error),
                            colors = ButtonDefaults.outlinedButtonColors(contentColor = MaterialTheme.colorScheme.error),
                        ) {
                            Text("Sign out")
                        }
                    }
                }
            }
            Spacer(Modifier.height(8.dp))
        }
    }
}

@Composable
private fun CustomInstructionsField(
    saved: String,
    onChange: (String) -> Unit,
) {
    // The stored value is trimmed, so binding the field to it would eat spaces and newlines while typing.
    var draft by remember { mutableStateOf(saved) }
    val colors = MaterialTheme.colorScheme
    OutlinedTextField(
        value = draft,
        onValueChange = {
            draft = it
            onChange(it)
        },
        modifier = Modifier.fillMaxWidth(),
        label = { Text("Instructions for Skydive") },
        placeholder = { Text("Reply in Spanish. Ask before sending messages.", color = colors.onSurfaceVariant) },
        supportingText = {
            Text("Sent to Skydive with every session, including voice assistant. Don’t include passwords.")
        },
        minLines = 3,
        maxLines = 8,
        shape = MaterialTheme.shapes.medium,
        keyboardOptions = KeyboardOptions(capitalization = KeyboardCapitalization.Sentences),
        colors =
            OutlinedTextFieldDefaults.colors(
                focusedContainerColor = colors.surfaceContainerLowest,
                unfocusedContainerColor = colors.surfaceContainerLowest,
                focusedBorderColor = colors.primary,
                unfocusedBorderColor = colors.outlineVariant,
            ),
    )
}

@RequiresApi(37)
@Composable
private fun HeadsetPermissionRow() {
    val context = LocalContext.current
    val permission = Manifest.permission.BLUETOOTH_CONNECT

    fun allowed() = context.checkSelfPermission(permission) == PackageManager.PERMISSION_GRANTED
    var granted by remember { mutableStateOf(allowed()) }
    val request = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) { granted = it }
    LifecycleEventEffect(Lifecycle.Event.ON_RESUME) { granted = allowed() }
    Row(verticalAlignment = Alignment.CenterVertically) {
        Column(Modifier.weight(1f)) {
            Text("Bluetooth headset", style = MaterialTheme.typography.titleMedium)
            Text(
                if (granted) {
                    "Nearby devices allowed for headset voice commands."
                } else {
                    "Optional. Allow Nearby devices to use the mic on the headset that started Freefall."
                },
                style = MaterialTheme.typography.bodyMedium,
            )
        }
        if (!granted) TextButton(onClick = { request.launch(permission) }) { Text("Allow") }
    }
}

@Composable
private fun VoiceAssistantSettingsPage(
    settings: SettingsSnapshot,
    signedIn: Boolean,
    screenControl: ScreenControlStatus,
    defaultAssistant: Boolean,
    microphoneGranted: Boolean,
    onRequestShizuku: () -> Unit,
    onRequestMicrophone: () -> Unit,
    onAllowLockedChange: (Boolean) -> Unit,
    onNotificationSummaryChange: (Boolean) -> Unit,
    canReadNotifications: Boolean,
    ignoringBatteryOptimizations: Boolean,
    virtualDisplaySupported: Boolean,
    onBack: () -> Unit,
    onDone: () -> Unit,
    onAssistantHandsFreeChange: (Boolean) -> Unit,
    onTtsModeChange: (TtsMode) -> Unit,
    onAssistantRetriggerInterruptChange: (Boolean) -> Unit,
) {
    val context = LocalContext.current
    Column(
        modifier =
            Modifier
                .fillMaxWidth()
                .verticalScroll(rememberScrollState())
                .padding(horizontal = 20.dp)
                .padding(bottom = 32.dp),
        verticalArrangement = Arrangement.spacedBy(16.dp),
    ) {
        Row(
            modifier = Modifier.fillMaxWidth(),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.SpaceBetween,
        ) {
            TextButton(onClick = onBack) { Text("‹ Settings") }
            Text("Voice assistant", style = MaterialTheme.typography.titleLarge, modifier = Modifier.weight(1f))
            TextButton(onClick = onDone) { Text("Done") }
        }

        SectionLabel("SETUP")
        BorderedCard {
            Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
                Text(
                    if (signedIn) "Signed in to ChatGPT" else "Sign in to ChatGPT on the main screen.",
                    style = MaterialTheme.typography.titleMedium,
                )
                HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                Row(verticalAlignment = Alignment.CenterVertically) {
                    Column(Modifier.weight(1f)) {
                        Text("Microphone", style = MaterialTheme.typography.titleMedium)
                        Text(
                            if (microphoneGranted) "Permission granted" else "Required for voice requests",
                            style = MaterialTheme.typography.bodyMedium,
                        )
                    }
                    if (!microphoneGranted) TextButton(onClick = onRequestMicrophone) { Text("Allow") }
                }
                if (Build.VERSION.SDK_INT >= 37) {
                    HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                    HeadsetPermissionRow()
                }
                HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                Row(verticalAlignment = Alignment.CenterVertically) {
                    Column(Modifier.weight(1f)) {
                        Text("Shizuku", style = MaterialTheme.typography.titleMedium)
                        Text(screenControl.shizukuAccess ?: "Checking availability…", style = MaterialTheme.typography.bodyMedium)
                    }
                    if (virtualDisplaySupported && !screenControl.shizukuReady) {
                        TextButton(onClick = onRequestShizuku) { Text("Set up") }
                    }
                }
                Text("Virtual display", style = MaterialTheme.typography.titleMedium)
                Text(
                    when {
                        !virtualDisplaySupported -> "Requires Android 13 or later and Shizuku."
                        !screenControl.shizukuReady -> "Start Shizuku and allow Freefall to connect."
                        else -> screenControl.virtualDisplayStatus ?: "Checked when you start a session."
                    },
                    style = MaterialTheme.typography.bodyMedium,
                )
                HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                Row(
                    modifier = Modifier.fillMaxWidth().padding(vertical = 2.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    Column(Modifier.weight(1f)) {
                        Text("Digital assistant", style = MaterialTheme.typography.titleMedium)
                        Text(
                            if (defaultAssistant) "Freefall is your default assistant." else "Choose Freefall for the assistant gesture.",
                            style = MaterialTheme.typography.bodyMedium,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                    TextButton(onClick = { context.openAssistantSettings() }) { Text("Choose") }
                }
                HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                Row(
                    modifier = Modifier.fillMaxWidth().padding(vertical = 2.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    Column(Modifier.weight(1f)) {
                        Text("Notification access", style = MaterialTheme.typography.titleMedium)
                        Text(
                            if (canReadNotifications) {
                                "Granted. Opening the virtual notification list shows its contents to Skydive."
                            } else {
                                "Allow Freefall to read, open, and dismiss notifications on the virtual display"
                            },
                            style = MaterialTheme.typography.bodyMedium,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                    if (!canReadNotifications) {
                        TextButton(onClick = { context.openNotificationListenerSettings() }) { Text("Allow") }
                    } else {
                        LeadGlyph(LeadGlyphKind.FILLED, MaterialTheme.colorScheme.primary)
                    }
                }
                HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                Row(
                    modifier = Modifier.fillMaxWidth().padding(vertical = 2.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    Column(Modifier.weight(1f)) {
                        Text("Unrestricted battery", style = MaterialTheme.typography.titleMedium)
                        Text(
                            if (ignoringBatteryOptimizations) {
                                "Exemption enabled. This may improve connections from sleep."
                            } else {
                                "An exemption may help Freefall reconnect from sleep."
                            },
                            style = MaterialTheme.typography.bodyMedium,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                    if (!ignoringBatteryOptimizations) {
                        TextButton(onClick = { context.openBatteryOptimizationSettings() }) { Text("Allow") }
                    } else {
                        LeadGlyph(LeadGlyphKind.FILLED, MaterialTheme.colorScheme.primary)
                    }
                }
            }
        }

        // 2. Session & speech
        SectionLabel("LAUNCH & SPEECH")
        BorderedCard {
            Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
                if (virtualDisplaySupported) {
                    SettingSwitchRow(
                        title = "Hands-free virtual display",
                        subtitle =
                            "Start with the mic and spoken replies on, even if they’re off in normal sessions. " +
                                "Skydive sees the Apps grid on the virtual display.",
                        checked = settings.assistantHandsFree,
                        onCheckedChange = onAssistantHandsFreeChange,
                    )
                    HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                    SettingSwitchRow(
                        title = "Allow use while locked",
                        subtitle =
                            "Anyone who invokes Freefall can use your signed-in apps and hear replies without unlocking. " +
                                "Android may light the lock screen. Applies to all virtual display sessions.",
                        checked = settings.allowLockedAssistant,
                        onCheckedChange = onAllowLockedChange,
                    )
                    HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                    SettingSwitchRow(
                        title = "Share notification summaries",
                        subtitle =
                            "With notification access, send up to 10 recent notifications to Skydive at the start of each " +
                                "virtual session, even if you never open the list.",
                        checked = settings.shareNotificationSummary,
                        onCheckedChange = onNotificationSummaryChange,
                    )
                    HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                }
                Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
                    Text("Speak replies in normal sessions", style = MaterialTheme.typography.titleMedium)
                    Text(
                        "Voice assistant mode always speaks replies aloud.",
                        style = MaterialTheme.typography.bodyMedium,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
                SegmentedRow(
                    options = listOf("OFF" to "Off", "LOCKED" to "When locked", "ALWAYS" to "Always"),
                    selected = settings.ttsMode.name,
                    onSelect = { onTtsModeChange(TtsMode.valueOf(it)) },
                )
            }
        }

        // 3. Interrupting
        SectionLabel("INTERRUPTING")
        BorderedCard {
            SettingSwitchRow(
                title = "Assistant gesture interrupts",
                subtitle =
                    "Use the gesture to stop speech and queued actions. Interrupting starts a new conversation on the " +
                        "same display. Wait for Listening before speaking.",
                checked = settings.assistantRetriggerInterrupt,
                onCheckedChange = onAssistantRetriggerInterruptChange,
            )
        }
        Spacer(Modifier.height(8.dp))
    }
}

@Composable
internal fun SectionLabel(
    title: String,
    trailing: String? = null,
) {
    Row(
        modifier = Modifier.fillMaxWidth(),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.SpaceBetween,
    ) {
        Text(
            text = title,
            style = MaterialTheme.typography.labelSmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
        if (trailing != null) {
            Text(
                text = trailing,
                style = MaterialTheme.typography.labelMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
    }
}

@Composable
internal fun BorderedCard(
    modifier: Modifier = Modifier,
    content: @Composable () -> Unit,
) {
    Surface(
        modifier = modifier.fillMaxWidth(),
        shape = MaterialTheme.shapes.medium,
        color = MaterialTheme.colorScheme.surfaceContainerLow,
        border = BorderStroke(1.dp, MaterialTheme.colorScheme.outlineVariant),
        tonalElevation = 0.dp,
        shadowElevation = 0.dp,
    ) {
        Box(Modifier.padding(14.dp)) { content() }
    }
}

@Composable
internal fun SettingSwitchRow(
    title: String,
    subtitle: String,
    checked: Boolean,
    onCheckedChange: (Boolean) -> Unit,
) {
    Row(
        modifier =
            Modifier
                .fillMaxWidth()
                .toggleable(value = checked, role = Role.Switch, onValueChange = onCheckedChange)
                .padding(vertical = 4.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Column(Modifier.weight(1f)) {
            Text(title, style = MaterialTheme.typography.titleMedium)
            Text(subtitle, style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
        Switch(checked = checked, onCheckedChange = null)
    }
}

@Composable
private fun RouteStatusRow(route: ScreenRouteStatus) {
    val extra = LocalFreefallColors.current
    val (glyph, color) =
        when (route.health) {
            ScreenRouteStatus.Health.READY -> LeadGlyphKind.FILLED to MaterialTheme.colorScheme.primary
            ScreenRouteStatus.Health.SETUP_NEEDED -> LeadGlyphKind.RING to extra.amber
            ScreenRouteStatus.Health.ERROR -> LeadGlyphKind.FILLED to MaterialTheme.colorScheme.error
        }
    Row(
        modifier = Modifier.fillMaxWidth(),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        LeadGlyph(glyph, color)
        Column(Modifier.weight(1f)) {
            Text(route.label, style = MaterialTheme.typography.titleMedium)
            Text(route.detail, style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
    }
}

@Composable
internal fun SegmentedRow(
    options: List<Pair<String, String>>,
    selected: String,
    onSelect: (String) -> Unit,
) {
    val colors = MaterialTheme.colorScheme
    Row(
        modifier =
            Modifier
                .fillMaxWidth()
                .clip(RoundedCornerShape(12.dp))
                .background(colors.surfaceContainerLowest)
                .border(1.dp, colors.outlineVariant, RoundedCornerShape(12.dp))
                .padding(3.dp),
        horizontalArrangement = Arrangement.spacedBy(2.dp),
    ) {
        options.forEach { (value, label) ->
            val isSelected = value == selected
            Box(
                modifier =
                    Modifier
                        .weight(1f)
                        .heightIn(min = 36.dp)
                        .clip(RoundedCornerShape(9.dp))
                        .background(if (isSelected) colors.primaryContainer else colors.surfaceContainerLowest)
                        .clickable { onSelect(value) }
                        .padding(horizontal = 6.dp, vertical = 8.dp),
                contentAlignment = Alignment.Center,
            ) {
                Text(
                    text = label,
                    style = MaterialTheme.typography.labelMedium,
                    color = if (isSelected) colors.onPrimaryContainer else colors.onSurfaceVariant,
                    maxLines = 1,
                )
            }
        }
    }
}
