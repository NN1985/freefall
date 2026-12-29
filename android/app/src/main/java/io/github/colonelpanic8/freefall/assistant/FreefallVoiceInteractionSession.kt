package io.github.colonelpanic8.freefall.assistant

import android.annotation.SuppressLint
import android.app.KeyguardManager
import android.content.Context
import android.content.Intent
import android.graphics.Color
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.os.Bundle
import android.os.PowerManager
import android.service.voice.VoiceInteractionSession
import android.text.TextUtils
import android.util.TypedValue
import android.view.Gravity
import android.view.HapticFeedbackConstants
import android.view.View
import android.view.ViewGroup
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import io.github.colonelpanic8.freefall.AssistantLaunchResult
import io.github.colonelpanic8.freefall.FreefallApplication
import io.github.colonelpanic8.freefall.MainActivity
import io.github.colonelpanic8.freefall.SessionUiState
import io.github.colonelpanic8.freefall.data.AppLog
import io.github.colonelpanic8.freefall.data.TtsMode
import io.github.colonelpanic8.freefall.skydive.FreefallTts
import io.github.colonelpanic8.freefall.skydive.SessionPhase
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.launch

class FreefallVoiceInteractionSession(
    context: Context,
) : VoiceInteractionSession(context) {
    private val card = AssistantCard(context, ::hide)

    override fun onCreateContentView(): View = card.createView()

    override fun onShow(
        args: Bundle?,
        showFlags: Int,
    ) {
        super.onShow(args, showFlags)
        card.show()
    }

    override fun onHide() {
        card.dismiss()
        super.onHide()
    }

    override fun onDestroy() {
        card.destroy()
        super.onDestroy()
    }
}

@SuppressLint("SetTextI18n")
internal class AssistantCard(
    private val context: Context,
    private val hide: () -> Unit,
) {
    private val app get() = context.applicationContext as FreefallApplication
    private val controller get() = app.controller
    private val keyguard get() = context.getSystemService(KeyguardManager::class.java)
    private val power get() = context.getSystemService(PowerManager::class.java)

    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private var collectJob: Job? = null
    private var noticeTts: FreefallTts? = null

    private var titleView: TextView? = null
    private var bodyView: TextView? = null
    private var interruptButton: TextView? = null
    private var muteButton: TextView? = null
    private var endButton: TextView? = null
    private var setupMessage: String? = null
    private var awaitingReady = false

    fun createView(): View {
        val dp = context.resources.displayMetrics.density

        fun px(value: Float): Int = (value * dp).toInt()

        val scroll = ScrollView(context)
        val root =
            object : FrameLayout(context) {
                override fun onMeasure(
                    widthMeasureSpec: Int,
                    heightMeasureSpec: Int,
                ) {
                    // The unfolded Pixel taskbar can intercept touches above the navigation inset.
                    val width = MeasureSpec.getSize(widthMeasureSpec) - paddingLeft - paddingRight
                    val expanded = minOf(width, MeasureSpec.getSize(heightMeasureSpec)) >= px(600f)
                    val params = scroll.layoutParams as FrameLayout.LayoutParams
                    params.width = if (expanded) px(504f) else ViewGroup.LayoutParams.MATCH_PARENT
                    params.gravity = if (expanded) Gravity.CENTER else Gravity.BOTTOM
                    super.onMeasure(widthMeasureSpec, heightMeasureSpec)
                }
            }.apply {
                layoutParams =
                    ViewGroup.LayoutParams(
                        ViewGroup.LayoutParams.MATCH_PARENT,
                        ViewGroup.LayoutParams.MATCH_PARENT,
                    )
                setBackgroundColor(Color.argb(96, 0, 0, 0))
                setOnClickListener { hide() }
                ViewCompat.setOnApplyWindowInsetsListener(this) { view, insets ->
                    val safe =
                        insets.getInsetsIgnoringVisibility(
                            WindowInsetsCompat.Type.systemBars() or
                                WindowInsetsCompat.Type.displayCutout() or
                                WindowInsetsCompat.Type.tappableElement(),
                        )
                    view.setPadding(safe.left, safe.top, safe.right, safe.bottom)
                    insets
                }
            }

        val cardBackground =
            GradientDrawable().apply {
                setColor(Color.rgb(20, 23, 28))
                cornerRadius = px(20f).toFloat()
                setStroke(px(1f), Color.rgb(54, 62, 74))
            }

        val card =
            LinearLayout(context).apply {
                orientation = LinearLayout.VERTICAL
                background = cardBackground
                setPadding(px(18f), px(16f), px(18f), px(16f))
                isClickable = true
                layoutParams =
                    FrameLayout
                        .LayoutParams(
                            ViewGroup.LayoutParams.MATCH_PARENT,
                            ViewGroup.LayoutParams.WRAP_CONTENT,
                            Gravity.BOTTOM,
                        ).apply {
                            setMargins(px(14f), px(14f), px(14f), px(28f))
                        }
            }

        val title =
            TextView(context).apply {
                text = "Freefall"
                setTextColor(Color.WHITE)
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 16f)
                setTypeface(typeface, Typeface.BOLD)
            }
        val body =
            TextView(context).apply {
                text = "Starting Freefall…"
                setTextColor(Color.rgb(196, 204, 214))
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 14f)
                maxLines = 4
                ellipsize = TextUtils.TruncateAt.END
                setPadding(0, px(6f), 0, px(12f))
            }

        fun buttonRow() =
            LinearLayout(context).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.END
            }

        fun pillButton(
            label: String,
            fill: Int,
            textColor: Int,
            onClick: () -> Unit,
        ): TextView =
            TextView(context).apply {
                text = label
                setTextColor(textColor)
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 13f)
                setTypeface(typeface, Typeface.BOLD)
                gravity = Gravity.CENTER
                minHeight = px(48f)
                setPadding(px(6f), px(8f), px(6f), px(8f))
                background =
                    GradientDrawable().apply {
                        setColor(fill)
                        cornerRadius = px(999f).toFloat()
                    }
                layoutParams =
                    LinearLayout
                        .LayoutParams(
                            0,
                            ViewGroup.LayoutParams.WRAP_CONTENT,
                            1f,
                        ).apply {
                            setMargins(px(3f), px(3f), px(3f), px(3f))
                        }
                setOnClickListener { onClick() }
            }

        val interrupt =
            pillButton("Interrupt", Color.rgb(59, 130, 246), Color.WHITE) {
                controller.interruptCurrentOutput()
            }.apply {
                visibility = View.GONE
            }
        val mute =
            pillButton("Mute", Color.rgb(42, 48, 58), Color.WHITE) {
                controller.toggleMute()
            }
        val end =
            pillButton("End", Color.rgb(198, 54, 62), Color.WHITE) {
                controller.endSession()
                hide()
            }
        val close =
            pillButton("Hide", Color.rgb(42, 48, 58), Color.rgb(212, 220, 230)) {
                hide()
            }

        card.addView(title)
        card.addView(body)
        card.addView(
            buttonRow().apply {
                addView(interrupt)
                addView(mute)
            },
        )
        card.addView(
            buttonRow().apply {
                addView(close)
                addView(end)
            },
        )
        scroll.addView(card)
        root.addView(
            scroll,
            FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT, Gravity.BOTTOM),
        )

        titleView = title
        bodyView = body
        interruptButton = interrupt
        muteButton = mute
        endButton = end
        if (collectJob != null || setupMessage != null) renderSession(controller.sessionState.value)
        return root
    }

    fun show(
        fromKeyguard: Boolean = false,
        headset: HeadsetRequest? = null,
    ) {
        dismiss()
        setupMessage = null
        val locked = fromKeyguard || keyguard?.isKeyguardLocked == true || keyguard?.isDeviceLocked == true || power?.isInteractive == false
        when (val result = controller.startFromAssistant(locked, headset)) {
            is AssistantLaunchResult.Started -> {
                if (!locked && !result.virtualDisplay && !result.assistantMode) {
                    hide()
                    return
                }
                awaitingReady = result.assistantMode
                observe()
            }

            AssistantLaunchResult.AlreadyActive -> {
                val state = controller.sessionState.value
                if (!state.assistantMode) {
                    if (!locked) openMainApp()
                    hide()
                    return
                }
                if (controller.settings.current.assistantRetriggerInterrupt && state.canInterrupt) {
                    controller.interruptCurrentOutput()
                }
                observe()
            }

            is AssistantLaunchResult.NeedsSetup -> {
                if (!locked) {
                    openMainApp()
                    hide()
                    return
                }
                setupMessage = result.reason
                renderSetupNotice(result.reason)
                if (controller.settings.current.ttsMode != TtsMode.OFF) {
                    noticeTts?.close()
                    noticeTts = FreefallTts(context).also { it.speak(result.reason) }
                }
            }
        }
    }

    fun dismiss() {
        awaitingReady = false
        collectJob?.cancel()
        collectJob = null
        noticeTts?.close()
        noticeTts = null
    }

    fun destroy() {
        dismiss()
        scope.cancel()
    }

    fun observe() {
        collectJob?.cancel()
        collectJob =
            scope.launch {
                controller.sessionState.collect { state ->
                    renderSession(state)
                }
            }
    }

    private fun renderSession(state: SessionUiState) {
        val message = setupMessage
        if (message != null) {
            renderSetupNotice(message)
            return
        }
        if (state.active && state.assistantMode && state.phase == SessionPhase.CONNECTING) awaitingReady = true
        if (awaitingReady && state.active && state.phase == SessionPhase.LISTENING && !state.micMuted && state.micIssue == null) {
            awaitingReady = false
            titleView?.performHapticFeedback(HapticFeedbackConstants.VIRTUAL_KEY)
        }
        val suffix =
            when {
                state.assistantMode -> " · Voice assistant"
                state.tvName != null -> " · ${state.tvName}"
                state.virtualDisplay -> " · Virtual display"
                else -> ""
            }
        titleView?.text =
            when {
                !state.active -> "Freefall stopped"
                state.phase == SessionPhase.CONNECTING -> "Connecting$suffix"
                state.speaking -> "Speaking$suffix"
                state.phase == SessionPhase.ACTING -> "Acting$suffix"
                state.micIssue != null -> "Microphone unavailable"
                state.phase == SessionPhase.THINKING -> "Thinking$suffix"
                state.micMuted -> "Mic muted$suffix"
                else -> "Listening$suffix"
            }
        bodyView?.text =
            when {
                !state.active -> state.errorBanner ?: state.latestReply ?: state.lastResult?.summary ?: "Session ended."
                state.micIssue != null -> state.micIssue
                state.phase == SessionPhase.CONNECTING -> state.statusLine
                !state.latestReply.isNullOrBlank() -> state.latestReply
                state.statusLine.isNotBlank() -> state.statusLine
                else -> "Speak a request for Freefall."
            }
        interruptButton?.visibility = if (state.canInterrupt) View.VISIBLE else View.GONE
        muteButton?.visibility = if (state.active) View.VISIBLE else View.GONE
        muteButton?.text = if (state.micMuted) "Unmute" else "Mute"
        endButton?.visibility = if (state.active) View.VISIBLE else View.GONE
    }

    private fun renderSetupNotice(reason: String) {
        titleView?.text = "Freefall"
        bodyView?.text = reason
        interruptButton?.visibility = View.GONE
        muteButton?.visibility = View.GONE
        endButton?.visibility = View.GONE
    }

    private fun openMainApp() {
        try {
            val intent =
                Intent(context, MainActivity::class.java).apply {
                    addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP)
                }
            context.startActivity(intent)
        } catch (error: RuntimeException) {
            AppLog.w("FreefallAssistant", "Could not open Freefall", error)
        }
    }
}
