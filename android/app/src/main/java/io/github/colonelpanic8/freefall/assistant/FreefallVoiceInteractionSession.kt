package io.github.colonelpanic8.freefall.assistant

import android.annotation.SuppressLint
import android.app.KeyguardManager
import android.content.Context
import android.content.Intent
import android.content.res.ColorStateList
import android.graphics.Color
import android.graphics.Rect
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.graphics.drawable.InsetDrawable
import android.graphics.drawable.RippleDrawable
import android.os.Build
import android.os.Bundle
import android.os.PowerManager
import android.service.voice.VoiceInteractionSession
import android.text.SpannableStringBuilder
import android.text.Spanned
import android.text.TextUtils
import android.text.style.ForegroundColorSpan
import android.util.TypedValue
import android.view.Gravity
import android.view.HapticFeedbackConstants
import android.view.View
import android.view.ViewGroup
import android.view.WindowInsets
import android.view.WindowManager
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
import io.github.colonelpanic8.freefall.skydive.overlay.FreefallMarkView
import io.github.colonelpanic8.freefall.skydive.overlay.MarkDot
import io.github.colonelpanic8.freefall.skydive.overlay.OverlayPalette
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

    override fun onCreateContentView(): View {
        window.window?.apply {
            addFlags(WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE)
            // A window reaching the system bars would restyle them over the app behind it.
            setLayout(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT)
            setGravity(Gravity.BOTTOM)
            if (Build.VERSION.SDK_INT >= 30) {
                attributes =
                    attributes.apply {
                        fitInsetsTypes = WindowInsets.Type.systemBars()
                        fitInsetsSides = WindowInsets.Side.all()
                        isFitInsetsIgnoringVisibility = true
                    }
            }
        }
        return card.createView()
    }

    override fun onComputeInsets(outInsets: Insets) {
        super.onComputeInsets(outInsets)
        outInsets.touchableInsets = Insets.TOUCHABLE_INSETS_REGION
        outInsets.touchableRegion.set(card.boundsInWindow())
    }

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

    private var cardFrame: View? = null
    private var cardBackground: GradientDrawable? = null
    private var markView: FreefallMarkView? = null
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
                    val width = MeasureSpec.getSize(widthMeasureSpec) - paddingLeft - paddingRight
                    val params = scroll.layoutParams as FrameLayout.LayoutParams
                    params.width = if (width >= px(480f)) px(340f) else ViewGroup.LayoutParams.MATCH_PARENT
                    val largeScreen = resources.configuration.smallestScreenWidthDp >= 600
                    // Large screens float a taskbar above the navigation inset, over this window.
                    params.bottomMargin = if (largeScreen) px(76f) else px(12f)
                    super.onMeasure(widthMeasureSpec, heightMeasureSpec)
                }
            }.apply {
                layoutParams =
                    ViewGroup.LayoutParams(
                        ViewGroup.LayoutParams.MATCH_PARENT,
                        ViewGroup.LayoutParams.MATCH_PARENT,
                    )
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

        val medium = Typeface.create("sans-serif-medium", Typeface.NORMAL)
        val surface =
            GradientDrawable().apply {
                setColor(OverlayPalette.SURFACE)
                cornerRadius = px(20f).toFloat()
                setStroke(px(1f), OverlayPalette.BORDER)
            }

        val card =
            LinearLayout(context).apply {
                orientation = LinearLayout.VERTICAL
                background = surface
                setPadding(px(14f), px(4f), px(8f), px(6f))
                isClickable = true
            }

        val mark = FreefallMarkView(context)
        val title =
            TextView(context).apply {
                text = "Freefall"
                setTextColor(OverlayPalette.TEXT)
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 14f)
                typeface = medium
                maxLines = 1
                ellipsize = TextUtils.TruncateAt.END
            }
        val body =
            TextView(context).apply {
                text = "Starting Freefall…"
                setTextColor(OverlayPalette.REPLY)
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 14f)
                setLineSpacing(px(3f).toFloat(), 1f)
                maxLines = 4
                ellipsize = TextUtils.TruncateAt.END
                setPadding(0, 0, px(6f), px(8f))
            }

        fun rounded(color: Int) =
            GradientDrawable().apply {
                setColor(color)
                cornerRadius = px(12f).toFloat()
            }

        fun textButton(
            label: String,
            fill: Int,
            textColor: Int,
            onClick: () -> Unit,
        ): TextView =
            TextView(context).apply {
                text = label
                setTextColor(textColor)
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 13f)
                typeface = medium
                gravity = Gravity.CENTER
                minWidth = px(64f)
                minHeight = px(48f)
                val ripple = RippleDrawable(ColorStateList.valueOf(textColor and 0x33FFFFFF), rounded(fill), rounded(Color.WHITE))
                // The touch target stays 48dp around a shorter visible button.
                background = InsetDrawable(ripple, 0, px(6f), 0, px(6f))
                setPadding(px(14f), 0, px(14f), 0)
                setOnClickListener { onClick() }
            }

        val interrupt =
            textButton("Interrupt", OverlayPalette.TOGGLE_ON_FILL, OverlayPalette.TOGGLE_ON_TEXT) {
                controller.interruptCurrentOutput()
            }.apply {
                visibility = View.GONE
            }
        val mute =
            textButton("Mute", OverlayPalette.RAISED, OverlayPalette.TEXT) {
                controller.toggleMute()
            }
        val end =
            textButton("End", OverlayPalette.STOP_TINT, OverlayPalette.STOP_TEXT) {
                controller.endSession()
                hide()
            }
        val close = textButton("Hide", Color.TRANSPARENT, OverlayPalette.MUTED) { hide() }.apply { setPadding(px(14f), 0, px(6f), 0) }

        fun wrap(weight: Float = 0f) =
            LinearLayout.LayoutParams(
                if (weight > 0f) 0 else ViewGroup.LayoutParams.WRAP_CONTENT,
                ViewGroup.LayoutParams.WRAP_CONTENT,
                weight,
            )

        card.addView(
            LinearLayout(context).apply {
                gravity = Gravity.CENTER_VERTICAL
                addView(mark, LinearLayout.LayoutParams(px(26f), px(26f)))
                addView(title, wrap(1f).apply { marginStart = px(10f) })
                addView(close, wrap())
            },
        )
        card.addView(body)
        // Mute and End hold their place at the edge while Interrupt comes and goes.
        val controls =
            LinearLayout(context).apply {
                gravity = Gravity.END
                addView(mute, wrap())
                addView(end, wrap().apply { marginStart = px(6f) })
                setPadding(0, 0, px(6f), 0)
            }
        if (context.resources.configuration.fontScale > 1.3f) {
            card.addView(interrupt, wrap())
            card.addView(controls)
        } else {
            card.addView(
                LinearLayout(context).apply {
                    addView(interrupt, wrap())
                    addView(controls, wrap(1f))
                },
            )
        }
        scroll.addView(card)
        root.addView(
            scroll,
            FrameLayout
                .LayoutParams(
                    ViewGroup.LayoutParams.MATCH_PARENT,
                    ViewGroup.LayoutParams.WRAP_CONTENT,
                    Gravity.BOTTOM or Gravity.END,
                ).apply {
                    setMargins(px(12f), px(12f), px(12f), px(12f))
                },
        )

        cardFrame = scroll
        cardBackground = surface
        markView = mark
        titleView = title
        bodyView = body
        interruptButton = interrupt
        muteButton = mute
        endButton = end
        if (collectJob != null || setupMessage != null) renderSession(controller.sessionState.value)
        return root
    }

    fun boundsInWindow(): Rect = Rect().also { cardFrame?.getGlobalVisibleRect(it) }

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
        val ready = state.phase == SessionPhase.LISTENING || state.phase == SessionPhase.NEW_CONVERSATION
        if (awaitingReady && state.active && ready && !state.micMuted && state.micIssue == null) {
            awaitingReady = false
            titleView?.performHapticFeedback(HapticFeedbackConstants.VIRTUAL_KEY)
        }
        val status =
            when {
                !state.active -> "Freefall stopped"
                state.phase == SessionPhase.CONNECTING -> "Connecting"
                state.speaking -> "Speaking"
                state.phase == SessionPhase.ACTING -> "Acting"
                state.micIssue != null -> "Microphone unavailable"
                state.phase == SessionPhase.THINKING -> "Thinking"
                state.phase.notice != null -> state.phase.notice
                state.micMuted -> "Mic muted"
                else -> "Listening"
            }
        val target =
            when {
                !state.active || state.assistantMode -> null
                state.tvName != null -> state.tvName
                state.virtualDisplay -> "Virtual display"
                else -> null
            }
        titleView?.text =
            SpannableStringBuilder(status).apply {
                if (target != null) append("  $target", ForegroundColorSpan(OverlayPalette.MUTED), Spanned.SPAN_EXCLUSIVE_EXCLUSIVE)
            }
        val busy =
            state.speaking || state.phase == SessionPhase.CONNECTING || state.phase == SessionPhase.ACTING ||
                state.phase == SessionPhase.THINKING
        renderTone(
            when {
                !state.active -> MarkDot.HOLLOW
                busy -> MarkDot.BREATHING
                state.micMuted || state.micIssue != null -> MarkDot.HOLLOW
                else -> MarkDot.SOLID
            },
            warning = state.active && (state.micIssue != null || state.phase == SessionPhase.SERVICE_ERROR),
        )
        val detail =
            when {
                !state.active -> state.errorBanner ?: state.latestReply ?: state.lastResult?.summary ?: "Session ended."
                state.micIssue != null -> state.micIssue
                state.phase == SessionPhase.CONNECTING || state.phase == SessionPhase.SERVICE_ERROR -> state.statusLine
                !state.latestReply.isNullOrBlank() -> state.latestReply
                state.phase == SessionPhase.LISTENING -> null
                else -> state.statusLine
            }
        bodyView?.text = detail
        bodyView?.visibility = if (detail.isNullOrBlank()) View.GONE else View.VISIBLE
        interruptButton?.visibility = if (state.canInterrupt) View.VISIBLE else View.GONE
        muteButton?.visibility = if (state.active) View.VISIBLE else View.GONE
        muteButton?.text = if (state.micMuted) "Unmute" else "Mute"
        muteButton?.setTextColor(if (state.micMuted) OverlayPalette.AMBER else OverlayPalette.TEXT)
        endButton?.visibility = if (state.active) View.VISIBLE else View.GONE
    }

    private fun renderSetupNotice(reason: String) {
        titleView?.text = "Freefall"
        renderTone(MarkDot.HOLLOW, warning = true)
        bodyView?.text = reason
        bodyView?.visibility = View.VISIBLE
        interruptButton?.visibility = View.GONE
        muteButton?.visibility = View.GONE
        endButton?.visibility = View.GONE
    }

    private fun renderTone(
        dot: MarkDot,
        warning: Boolean,
    ) {
        markView?.dot = dot
        titleView?.setTextColor(if (warning) OverlayPalette.AMBER else OverlayPalette.TEXT)
        val border = if (warning) OverlayPalette.AMBER else OverlayPalette.BORDER
        cardBackground?.setStroke(
            context.resources.displayMetrics.density
                .toInt(),
            border,
        )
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
