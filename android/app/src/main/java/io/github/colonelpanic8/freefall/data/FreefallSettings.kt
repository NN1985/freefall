package io.github.colonelpanic8.freefall.data

import android.content.Context
import androidx.core.content.edit
import io.github.colonelpanic8.freefall.auth.SecretStore
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow

enum class ThemeMode {
    SYSTEM,
    LIGHT,
    DARK,
}

enum class OverlayRestMode(
    val label: String,
) {
    BEAD("Bead"),
    PILL("Pill"),
    MINIMAL("Minimal"),
    ;

    companion object {
        val options = entries.map { it.name to it.label }
    }
}

enum class TtsMode {
    OFF,
    LOCKED,
    ALWAYS,
}

data class SettingsSnapshot(
    val liveMic: Boolean = true,
    val effort: String = "low",
    val customInstructions: String = "",
    val backends: List<String> = listOf("shizuku", "portal"),
    val virtualDisplay: Boolean = false,
    val assistantHandsFree: Boolean = true,
    val allowLockedAssistant: Boolean = false,
    val shareNotificationSummary: Boolean = false,
    val ttsMode: TtsMode = TtsMode.LOCKED,
    val assistantRetriggerInterrupt: Boolean = true,
    val portalPort: Int = 8080,
    val hasPortalToken: Boolean = false,
    val floatingPill: Boolean = true,
    val restMode: OverlayRestMode = OverlayRestMode.BEAD,
    val tapFeedback: Boolean = true,
    val showInk: Boolean = true,
    val clearOnStop: Boolean = true,
    val themeMode: ThemeMode = ThemeMode.SYSTEM,
    /** ID of the paired TV to control, or null for this phone. */
    val tvTarget: String? = null,
    val tvToasts: Boolean = true,
)

class FreefallSettings(
    context: Context,
    private val secrets: SecretStore = SecretStore(context),
) {
    private val prefs = context.applicationContext.getSharedPreferences(FILE, Context.MODE_PRIVATE)
    private val access = context.applicationContext.getSharedPreferences("freefall.access", Context.MODE_PRIVATE)
    private val mutable = MutableStateFlow(load())
    val state: StateFlow<SettingsSnapshot> = mutable.asStateFlow()

    val current: SettingsSnapshot get() = mutable.value

    fun setLiveMic(enabled: Boolean) {
        prefs.edit { putBoolean(KEY_LIVE_MIC, enabled) }
        mutable.value = mutable.value.copy(liveMic = enabled)
    }

    fun setEffort(effort: String) {
        if (effort !in EFFORTS) return
        prefs.edit { putString(KEY_EFFORT, effort) }
        mutable.value = mutable.value.copy(effort = effort)
    }

    /** Sent to Skydive at the start of every session. Blank text removes the setting. */
    fun setCustomInstructions(text: String) {
        val trimmed = text.trim()
        if (trimmed == current.customInstructions) return
        prefs.edit {
            if (trimmed.isEmpty()) remove(KEY_CUSTOM_INSTRUCTIONS) else putString(KEY_CUSTOM_INSTRUCTIONS, trimmed)
        }
        mutable.value = mutable.value.copy(customInstructions = trimmed)
    }

    fun setBackends(backends: List<String>) {
        val clean = backends.filter { it == "shizuku" || it == "portal" }.distinct().ifEmpty { listOf("shizuku", "portal") }
        prefs.edit { putString(KEY_BACKENDS, clean.joinToString(",")) }
        mutable.value = mutable.value.copy(backends = clean)
    }

    fun setVirtualDisplay(enabled: Boolean) {
        prefs.edit { putBoolean(KEY_VIRTUAL_DISPLAY, enabled) }
        mutable.value = mutable.value.copy(virtualDisplay = enabled)
    }

    fun setAssistantHandsFree(enabled: Boolean) {
        prefs.edit { putBoolean(KEY_ASSISTANT_HANDS_FREE, enabled) }
        mutable.value = mutable.value.copy(assistantHandsFree = enabled)
    }

    fun setAllowLockedAssistant(enabled: Boolean) {
        access.edit { putBoolean(KEY_LOCKED_ASSISTANT, enabled) }
        mutable.value = mutable.value.copy(allowLockedAssistant = enabled)
    }

    fun setShareNotificationSummary(enabled: Boolean) {
        access.edit { putBoolean(KEY_NOTIFICATION_SUMMARY, enabled) }
        mutable.value = mutable.value.copy(shareNotificationSummary = enabled)
    }

    fun setTtsMode(mode: TtsMode) {
        prefs.edit { putString(KEY_TTS_MODE, mode.name) }
        mutable.value = mutable.value.copy(ttsMode = mode)
    }

    fun setAssistantRetriggerInterrupt(enabled: Boolean) {
        prefs.edit { putBoolean(KEY_ASSISTANT_RETRIGGER_INTERRUPT, enabled) }
        mutable.value = mutable.value.copy(assistantRetriggerInterrupt = enabled)
    }

    fun setPortalPort(port: Int) {
        if (port !in 1..65535) return
        prefs.edit { putInt(KEY_PORTAL_PORT, port) }
        mutable.value = mutable.value.copy(portalPort = port)
    }

    fun portalToken(): String? = secrets.read(SECRET_PORTAL_TOKEN)?.takeIf { it.isNotBlank() }

    fun setPortalToken(token: String) {
        val trimmed = token.trim()
        if (trimmed.isEmpty()) {
            secrets.clear(SECRET_PORTAL_TOKEN)
        } else {
            secrets.write(SECRET_PORTAL_TOKEN, trimmed)
        }
        mutable.value = mutable.value.copy(hasPortalToken = trimmed.isNotEmpty())
    }

    fun setFloatingPill(enabled: Boolean) {
        prefs.edit { putBoolean(KEY_FLOATING_PILL, enabled) }
        mutable.value = mutable.value.copy(floatingPill = enabled)
    }

    fun setRestMode(mode: OverlayRestMode) {
        prefs.edit { putString(KEY_REST_MODE, mode.name) }
        mutable.value = mutable.value.copy(restMode = mode)
    }

    fun setTapFeedback(enabled: Boolean) {
        prefs.edit { putBoolean(KEY_TAP_FEEDBACK, enabled) }
        mutable.value = mutable.value.copy(tapFeedback = enabled)
    }

    fun setShowInk(enabled: Boolean) {
        prefs.edit { putBoolean(KEY_SHOW_INK, enabled) }
        mutable.value = mutable.value.copy(showInk = enabled)
    }

    fun setClearOnStop(enabled: Boolean) {
        prefs.edit { putBoolean(KEY_CLEAR_ON_STOP, enabled) }
        mutable.value = mutable.value.copy(clearOnStop = enabled)
    }

    fun setThemeMode(mode: ThemeMode) {
        prefs.edit { putString(KEY_THEME, mode.name) }
        mutable.value = mutable.value.copy(themeMode = mode)
    }

    fun setTvTarget(id: String?) {
        prefs.edit { if (id == null) remove(KEY_TV_TARGET) else putString(KEY_TV_TARGET, id) }
        mutable.value = mutable.value.copy(tvTarget = id)
    }

    fun setTvToasts(enabled: Boolean) {
        prefs.edit { putBoolean(KEY_TV_TOASTS, enabled) }
        mutable.value = mutable.value.copy(tvToasts = enabled)
    }

    /** Per-orientation HUD pill anchor stored as UI state, not portable config. */
    fun loadHudPosition(landscape: Boolean): Pair<Boolean, Float>? {
        val prefix = if (landscape) "hud_land_" else "hud_port_"
        if (!prefs.contains("${prefix}y")) return null
        return prefs.getBoolean("${prefix}right", true) to prefs.getFloat("${prefix}y", 0.16f).coerceIn(0f, 1f)
    }

    fun saveHudPosition(
        landscape: Boolean,
        dockRight: Boolean,
        yFraction: Float,
    ) {
        val prefix = if (landscape) "hud_land_" else "hud_port_"
        prefs.edit {
            putBoolean("${prefix}right", dockRight)
            putFloat("${prefix}y", yFraction.coerceIn(0f, 1f))
        }
    }

    private fun load(): SettingsSnapshot {
        val backends =
            prefs
                .getString(KEY_BACKENDS, "shizuku,portal")
                .orEmpty()
                .split(',')
                .map(String::trim)
                .filter { it == "shizuku" || it == "portal" }
                .distinct()
                .ifEmpty { listOf("shizuku", "portal") }
        val effort = prefs.getString(KEY_EFFORT, "low").orEmpty().takeIf { it in EFFORTS } ?: "low"
        val rest =
            runCatching { OverlayRestMode.valueOf(prefs.getString(KEY_REST_MODE, OverlayRestMode.BEAD.name).orEmpty()) }
                .getOrDefault(OverlayRestMode.BEAD)
        val theme =
            runCatching { ThemeMode.valueOf(prefs.getString(KEY_THEME, ThemeMode.SYSTEM.name).orEmpty()) }
                .getOrDefault(ThemeMode.SYSTEM)
        val tts =
            runCatching { TtsMode.valueOf(prefs.getString(KEY_TTS_MODE, TtsMode.LOCKED.name).orEmpty()) }
                .getOrDefault(TtsMode.LOCKED)
        return SettingsSnapshot(
            liveMic = prefs.getBoolean(KEY_LIVE_MIC, true),
            effort = effort,
            customInstructions = prefs.getString(KEY_CUSTOM_INSTRUCTIONS, null).orEmpty().trim(),
            backends = backends,
            virtualDisplay = prefs.getBoolean(KEY_VIRTUAL_DISPLAY, false),
            assistantHandsFree = prefs.getBoolean(KEY_ASSISTANT_HANDS_FREE, true),
            allowLockedAssistant = access.getBoolean(KEY_LOCKED_ASSISTANT, false),
            shareNotificationSummary = access.getBoolean(KEY_NOTIFICATION_SUMMARY, false),
            ttsMode = tts,
            assistantRetriggerInterrupt = prefs.getBoolean(KEY_ASSISTANT_RETRIGGER_INTERRUPT, true),
            portalPort = prefs.getInt(KEY_PORTAL_PORT, 8080).coerceIn(1, 65535),
            hasPortalToken = !portalToken().isNullOrBlank(),
            floatingPill = prefs.getBoolean(KEY_FLOATING_PILL, true),
            restMode = rest,
            tapFeedback = prefs.getBoolean(KEY_TAP_FEEDBACK, true),
            showInk = prefs.getBoolean(KEY_SHOW_INK, true),
            clearOnStop = prefs.getBoolean(KEY_CLEAR_ON_STOP, true),
            themeMode = theme,
            tvTarget = prefs.getString(KEY_TV_TARGET, null),
            tvToasts = prefs.getBoolean(KEY_TV_TOASTS, true),
        )
    }

    companion object {
        val EFFORTS = listOf("none", "xlow", "low", "medium", "high", "xhigh")
        private const val FILE = "freefall.settings"
        private const val KEY_LIVE_MIC = "live_mic"
        private const val KEY_EFFORT = "effort"
        private const val KEY_CUSTOM_INSTRUCTIONS = "custom_instructions"
        private const val KEY_BACKENDS = "backends"
        private const val KEY_VIRTUAL_DISPLAY = "virtual_display"
        private const val KEY_ASSISTANT_HANDS_FREE = "assistant_hands_free"
        private const val KEY_LOCKED_ASSISTANT = "allow_locked_assistant"
        private const val KEY_NOTIFICATION_SUMMARY = "share_notification_summary"
        private const val KEY_TTS_MODE = "tts_mode"
        private const val KEY_ASSISTANT_RETRIGGER_INTERRUPT = "assistant_retrigger_interrupt"
        private const val KEY_PORTAL_PORT = "portal_port"
        private const val KEY_FLOATING_PILL = "floating_pill"
        private const val KEY_REST_MODE = "rest_mode"
        private const val KEY_TAP_FEEDBACK = "tap_feedback"
        private const val KEY_SHOW_INK = "show_ink"
        private const val KEY_CLEAR_ON_STOP = "clear_on_stop"
        private const val KEY_THEME = "theme"
        private const val KEY_TV_TARGET = "tv_target"
        private const val KEY_TV_TOASTS = "tv_toasts"
        private const val SECRET_PORTAL_TOKEN = "portal.token"
    }
}
