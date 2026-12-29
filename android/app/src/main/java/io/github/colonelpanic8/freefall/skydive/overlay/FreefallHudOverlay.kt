package io.github.colonelpanic8.freefall.skydive.overlay

import android.animation.ValueAnimator
import android.annotation.SuppressLint
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.res.Configuration
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.graphics.PixelFormat
import android.graphics.Rect
import android.graphics.RectF
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.graphics.drawable.InsetDrawable
import android.hardware.display.DisplayManager
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.text.TextUtils
import android.util.TypedValue
import android.view.Choreographer
import android.view.Display
import android.view.Gravity
import android.view.HapticFeedbackConstants
import android.view.MotionEvent
import android.view.View
import android.view.ViewConfiguration
import android.view.WindowManager
import android.view.animation.DecelerateInterpolator
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import android.widget.Toast
import androidx.annotation.RequiresApi
import androidx.core.graphics.ColorUtils
import io.github.colonelpanic8.freefall.R
import io.github.colonelpanic8.freefall.data.FreefallSettings
import io.github.colonelpanic8.freefall.data.OverlayRestMode
import io.github.colonelpanic8.freefall.data.SettingsSnapshot
import io.github.colonelpanic8.freefall.skydive.InputVisual
import io.github.colonelpanic8.freefall.skydive.ScreenDetail
import kotlinx.coroutines.suspendCancellableCoroutine
import kotlin.coroutines.resume
import kotlin.math.abs
import kotlin.math.hypot
import kotlin.math.roundToInt

internal enum class HudTone {
    LISTENING,
    ACTING,
    MUTED_OR_WARN,
    ERROR,
}

internal enum class HudMode {
    BEAD,
    PILL,
    PEEK,
    CARD,
    BANNER,
    ;

    fun forStatus(
        style: OverlayRestMode,
        tone: HudTone,
        warning: Boolean,
        reveal: Boolean = false,
    ): HudMode =
        when {
            this == CARD -> CARD
            style == OverlayRestMode.MINIMAL -> if (warning) PILL else BEAD
            this == BANNER -> PILL
            this == BEAD && (reveal || tone == HudTone.ACTING || warning || style == OverlayRestMode.PILL) -> PILL
            else -> this
        }
}

internal enum class HudCardPage {
    REPLY,
    CONTROLS,
}

internal interface HudActions {
    fun onToggleMute()

    fun onClearInk()

    fun onOpenApp()

    fun onOpenSettings()

    fun onEndSession()

    fun onSetEffort(effort: String)

    fun onSetTapFeedback(enabled: Boolean)

    fun onSetShowInk(enabled: Boolean)

    fun onSetRestMode(mode: OverlayRestMode)

    fun onBoundsChanged()
}

/**
 * Window 2: Touchable, non-focusable floating Freefall HUD pill / bead / peek / card / stop banner.
 * Added after Window 1 so it stays on top of ink while never stealing keyboard focus.
 * All calls must run on the main thread.
 */
@RequiresApi(26)
@SuppressLint("ClickableViewAccessibility")
internal class FreefallHudOverlay(
    context: Context,
    private val actions: HudActions,
    private val settings: () -> SettingsSnapshot,
    private val loadPosition: (Boolean) -> Pair<Boolean, Float>?,
    private val savePosition: (Boolean, Boolean, Float) -> Unit,
    displayId: Int = Display.DEFAULT_DISPLAY,
) {
    private val windowType = WindowManager.LayoutParams.TYPE_APPLICATION_OVERLAY
    private val windowContext =
        if (Build.VERSION.SDK_INT >= 30) {
            val dm = checkNotNull(context.getSystemService(DisplayManager::class.java))
            val screen = checkNotNull(dm.getDisplay(displayId))
            context.createDisplayContext(screen).createWindowContext(windowType, null)
        } else {
            context
        }
    private val manager = checkNotNull(windowContext.getSystemService(WindowManager::class.java))
    private val handler = Handler(Looper.getMainLooper())
    private val density = windowContext.resources.displayMetrics.density
    private val touchSlop = ViewConfiguration.get(windowContext).scaledTouchSlop
    private val longPressTimeoutMs = ViewConfiguration.getLongPressTimeout().toLong()

    private var root: HudRootView? = null
    private var params: WindowManager.LayoutParams? = null
    private var mode = HudMode.PILL
    private var cardPage = HudCardPage.REPLY
    private var tone = HudTone.LISTENING
    private var statusText = "Listening"
    private var replyText: String? = null
    private var lastActionText: String? = null
    private var micActive = true
    private var micLevel: (() -> Float)? = null
    private var hasWarning = false
    private var bannerTitle = ""
    private var bannerReason = ""
    private var bannerIsError = false

    private var dockRight = true
    private var yFraction = 0.14f
    private var userDragged = false
    private var autoPlaced = false
    private var displacedHomeY: Int? = null
    private var snapAnimator: ValueAnimator? = null

    private val tuckRunnable =
        Runnable {
            if (mode == HudMode.PEEK || mode == HudMode.CARD) {
                collapse()
            } else if (mode == HudMode.PILL && canTuckToBead()) {
                setMode(HudMode.BEAD)
            }
        }

    private val returnHomeRunnable =
        Runnable {
            val homeY = displacedHomeY ?: return@Runnable
            displacedHomeY = null
            animateY(homeY)
        }

    private val dismissBannerRunnable =
        Runnable {
            if (mode == HudMode.BANNER && !bannerIsError) close()
        }

    val isVisible: Boolean get() = root != null

    fun currentBounds(): Rect? {
        val v = root ?: return null
        val p = params ?: return null
        val w = v.measuredWidth
        val h = v.measuredHeight
        if (w <= 0 || h <= 0) return null
        return Rect(p.x, p.y, p.x + w, p.y + h)
    }

    fun show(
        status: String,
        tone: HudTone,
        micActive: Boolean,
        level: (() -> Float)?,
        hasWarning: Boolean = false,
        reveal: Boolean = false,
        lastAction: String? = this.lastActionText,
        detail: ScreenDetail? = null,
    ): Boolean {
        if (!overlayPermissionGranted(windowContext)) return false
        val warningChanged = this.hasWarning != hasWarning
        this.statusText = status
        this.tone = tone
        this.micActive = micActive
        this.micLevel = level
        this.hasWarning = hasWarning
        this.lastActionText = lastAction
        if (root == null) {
            mode = HudMode.PILL
            restorePosition()
            if (!autoPlaced && !userDragged && detail != null) {
                pickInitialSlot(detail)
                autoPlaced = true
            }
            if (!open()) return false
        }
        mode = mode.forStatus(settings().restMode, tone, hasWarning, reveal)
        if (mode == HudMode.CARD && cardPage == HudCardPage.CONTROLS && !warningChanged) return true
        render()
        if (mode != HudMode.CARD) scheduleAutoCollapse()
        return true
    }

    fun showReplyPeek(reply: String) {
        replyText = reply
        if (root == null || mode == HudMode.BANNER) return
        if (mode == HudMode.CARD && cardPage == HudCardPage.CONTROLS) return
        if (mode != HudMode.CARD) {
            mode = HudMode.PEEK.forStatus(settings().restMode, tone, hasWarning)
        }
        render()
        if (mode != HudMode.CARD) scheduleAutoCollapse()
    }

    fun showStopBanner(
        title: String,
        reason: String,
        isError: Boolean,
    ): Boolean {
        if (!overlayPermissionGranted(windowContext)) return false
        cancelTimers()
        bannerTitle = title
        bannerReason = reason
        bannerIsError = isError
        mode = HudMode.BANNER
        if (root == null && !open()) return false
        render()
        if (!isError) {
            handler.postDelayed(dismissBannerRunnable, BANNER_INFO_MS)
        }
        return true
    }

    fun bringToFront() {
        val currentRoot = root ?: return
        val currentParams = params ?: return
        runCatching {
            manager.removeViewImmediate(currentRoot)
            manager.addView(currentRoot, currentParams)
        }
    }

    /**
     * Moves the touchable pill out of the way before injecting a tap or swipe that comes
     * within 14dp of it, then waits two choreographer frames so WindowManager commits.
     */
    suspend fun stepAsideFor(visual: InputVisual) {
        val bounds = currentBounds() ?: return
        if (mode == HudMode.BANNER) return
        val pad = dp(14)
        val expanded = Rect(bounds.left - pad, bounds.top - pad, bounds.right + pad, bounds.bottom + pad)
        val conflict =
            when (visual) {
                is InputVisual.Tap -> {
                    expanded.contains(visual.at.x, visual.at.y)
                }

                is InputVisual.Swipe -> {
                    segmentIntersectsRect(visual.start.x, visual.start.y, visual.end.x, visual.end.y, expanded)
                }

                is InputVisual.Pinch -> {
                    segmentIntersectsRect(visual.startA.x, visual.startA.y, visual.endA.x, visual.endA.y, expanded) ||
                        segmentIntersectsRect(visual.startB.x, visual.startB.y, visual.endB.x, visual.endB.y, expanded)
                }
            }
        if (!conflict) return
        val p = params ?: return
        snapAnimator?.cancel()
        collapse()
        if (displacedHomeY == null) displacedHomeY = p.y
        val screenH = screenHeight()
        val topBound = statusBarHeight() + dp(8)
        val bottomBound = screenH - navBarHeight() - dp(8)
        val hudHeight = (root?.measuredHeight?.takeIf { it > 0 } ?: dp(52))
        val targetMinY =
            when (visual) {
                is InputVisual.Tap -> visual.at.y
                is InputVisual.Swipe -> minOf(visual.start.y, visual.end.y)
                is InputVisual.Pinch -> minOf(visual.startA.y, visual.endA.y, visual.startB.y, visual.endB.y)
            }
        val targetMaxY =
            when (visual) {
                is InputVisual.Tap -> visual.at.y
                is InputVisual.Swipe -> maxOf(visual.start.y, visual.end.y)
                is InputVisual.Pinch -> maxOf(visual.startA.y, visual.endA.y, visual.startB.y, visual.endB.y)
            }
        val aboveY = targetMinY - pad - hudHeight
        val belowY = targetMaxY + pad
        val nextY =
            when {
                aboveY >= topBound -> aboveY
                belowY + hudHeight <= bottomBound -> belowY
                else -> if (abs(aboveY - topBound) < abs(belowY + hudHeight - bottomBound)) topBound else bottomBound - hudHeight
            }.coerceIn(topBound, maxOf(topBound, bottomBound - hudHeight))
        p.y = nextY
        applyLayout()
        handler.removeCallbacks(returnHomeRunnable)
        handler.postDelayed(returnHomeRunnable, RETURN_HOME_MS)
        awaitFrames(2)
    }

    fun close() {
        cancelTimers()
        snapAnimator?.cancel()
        snapAnimator = null
        displacedHomeY = null
        val current = root ?: return
        root = null
        params = null
        runCatching { manager.removeViewImmediate(current) }
        actions.onBoundsChanged()
    }

    private fun open(): Boolean {
        val container = HudRootView(windowContext)
        val layoutParams =
            WindowManager
                .LayoutParams(
                    WindowManager.LayoutParams.WRAP_CONTENT,
                    WindowManager.LayoutParams.WRAP_CONTENT,
                    windowType,
                    WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE or
                        WindowManager.LayoutParams.FLAG_LAYOUT_IN_SCREEN or
                        WindowManager.LayoutParams.FLAG_WATCH_OUTSIDE_TOUCH,
                    PixelFormat.TRANSLUCENT,
                ).apply {
                    gravity = Gravity.TOP or Gravity.START
                    title = "Freefall controls"
                    alpha = 1.0f
                    windowAnimations = 0
                    if (Build.VERSION.SDK_INT >= 34) setCanPlayMoveAnimation(false)
                    if (Build.VERSION.SDK_INT >= 30) {
                        fitInsetsTypes = 0
                        layoutInDisplayCutoutMode = WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_ALWAYS
                    }
                }
        try {
            manager.addView(container, layoutParams)
        } catch (_: WindowManager.BadTokenException) {
            return false
        } catch (_: WindowManager.InvalidDisplayException) {
            return false
        } catch (_: SecurityException) {
            return false
        }
        root = container
        params = layoutParams
        return true
    }

    private fun setMode(
        next: HudMode,
        page: HudCardPage = cardPage,
    ) {
        if (mode == next && cardPage == page) return
        mode = next
        cardPage = page
        render()
        scheduleAutoCollapse()
    }

    private fun openControlsCard(trigger: View) {
        trigger.performHapticFeedback(HapticFeedbackConstants.LONG_PRESS)
        setMode(HudMode.CARD, HudCardPage.CONTROLS)
    }

    private fun collapse() {
        setMode(HudMode.PILL.forStatus(settings().restMode, tone, hasWarning))
    }

    private fun render() {
        val container = root ?: return
        // Replacing a pressed child cancels its click, including End, during rapid status updates.
        if (container.touching && mode != HudMode.BANNER) {
            container.refreshOnRelease = true
            return
        }
        container.removeAllViews()
        val content =
            when (mode) {
                HudMode.BEAD -> buildBead()
                HudMode.PILL -> buildPill(includePeek = false)
                HudMode.PEEK -> buildPill(includePeek = true)
                HudMode.CARD -> buildCard()
                HudMode.BANNER -> buildBanner()
            }
        container.addView(content)
        container.measure(
            View.MeasureSpec.makeMeasureSpec(screenWidth(), View.MeasureSpec.AT_MOST),
            View.MeasureSpec.makeMeasureSpec(screenHeight(), View.MeasureSpec.AT_MOST),
        )
        positionForMode(container.measuredWidth, container.measuredHeight)
        applyLayout()
    }

    private fun positionForMode(
        measuredW: Int,
        measuredH: Int,
    ) {
        val p = params ?: return
        val sw = screenWidth()
        val sh = screenHeight()
        val topBound = statusBarHeight() + dp(8)
        val bottomBound = sh - navBarHeight() - dp(8)
        val edge = dp(8)
        if (mode == HudMode.BANNER) {
            p.x = ((sw - measuredW) / 2).coerceAtLeast(dp(12))
            p.y = topBound
            return
        }
        val availableY = (bottomBound - topBound - measuredH).coerceAtLeast(0)
        p.x = if (dockRight) (sw - edge - measuredW).coerceAtLeast(edge) else edge
        val homeY = topBound + (availableY * yFraction).roundToInt()
        if (displacedHomeY == null) {
            p.y = homeY
        } else {
            displacedHomeY = homeY
            p.y = p.y.coerceIn(topBound, topBound + availableY)
        }
    }

    private fun buildBead(): View {
        val minimal = settings().restMode == OverlayRestMode.MINIMAL
        val size = dp(44)
        val circle =
            GradientDrawable().apply {
                shape = GradientDrawable.OVAL
                setColor(if (minimal) ColorUtils.setAlphaComponent(OverlayPalette.SURFACE, 150) else OverlayPalette.SURFACE)
                setStroke(dp(2), stateAccentColor())
            }
        val frame =
            FrameLayout(windowContext).apply {
                layoutParams = FrameLayout.LayoutParams(size, size)
                contentDescription = "Freefall screen sharing. $statusText. Show controls"
                alpha = if (minimal) 1f else 0.88f
                elevation = if (minimal) 0f else dpF(3f)
                background = if (minimal) InsetDrawable(circle, dp(6)) else circle
                val mark =
                    FreefallMarkView(windowContext).apply {
                        val pad = if (minimal) dp(6) else dp(10)
                        setPadding(pad, pad, pad, pad)
                        dot = if (micActive) MarkDot.SOLID else MarkDot.HOLLOW
                    }
                addView(mark, FrameLayout.LayoutParams(FrameLayout.LayoutParams.MATCH_PARENT, FrameLayout.LayoutParams.MATCH_PARENT))
            }
        attachDrag(frame, onLongPress = { openControlsCard(frame) }) {
            if (minimal) setMode(HudMode.CARD, HudCardPage.REPLY) else setMode(HudMode.PILL)
        }
        return frame
    }

    private fun buildPill(includePeek: Boolean): View {
        val wrapper =
            LinearLayout(windowContext).apply {
                orientation = LinearLayout.VERTICAL
                elevation = dpF(3f)
                background =
                    GradientDrawable().apply {
                        setColor(OverlayPalette.SURFACE)
                        setStroke(dp(1), if (hasWarning) OverlayPalette.AMBER else OverlayPalette.BORDER)
                        cornerRadius = dpF(22f)
                    }
            }
        val row =
            LinearLayout(windowContext).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
                minimumHeight = dp(44)
                setPadding(dp(4), 0, dp(4), 0)
            }
        val mark = FreefallMarkView(windowContext).apply { setPadding(dp(7), dp(7), dp(7), dp(7)) }
        row.addView(mark, LinearLayout.LayoutParams(dp(36), dp(36)))

        // Mic button: short tap toggles mute, drag moves pill, NO long-press controls override.
        val wave =
            WaveformButton(windowContext).apply {
                update(if (micActive) micLevel else null, tone)
                contentDescription = if (micActive) "Mute microphone" else "Unmute microphone"
            }
        attachDrag(wave, onLongPress = null) { actions.onToggleMute() }
        row.addView(wave, LinearLayout.LayoutParams(dp(40), dp(44)))

        val status =
            TextView(windowContext).apply {
                text = statusText
                setTextColor(if (hasWarning) OverlayPalette.AMBER else OverlayPalette.TEXT)
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 13f)
                typeface = Typeface.create("sans-serif-medium", Typeface.NORMAL)
                maxLines = 1
                ellipsize = TextUtils.TruncateAt.END
                maxWidth = dp(138)
                setPadding(dp(4), 0, dp(8), 0)
            }
        attachDrag(status, onLongPress = { openControlsCard(status) }) { setMode(HudMode.CARD, HudCardPage.REPLY) }
        row.addView(status, LinearLayout.LayoutParams(LinearLayout.LayoutParams.WRAP_CONTENT, LinearLayout.LayoutParams.WRAP_CONTENT))

        // Stop button: short tap ends session, drag moves pill, NO long-press controls override.
        val stop = StopCircleButton(windowContext).apply { contentDescription = "End Freefall" }
        attachDrag(stop, onLongPress = null) { actions.onEndSession() }
        row.addView(stop, LinearLayout.LayoutParams(dp(36), dp(36)))
        wrapper.addView(row, LinearLayout.LayoutParams(LinearLayout.LayoutParams.WRAP_CONTENT, dp(44)))

        if (includePeek && !replyText.isNullOrBlank()) {
            val divider = View(windowContext).apply { setBackgroundColor(OverlayPalette.BORDER) }
            wrapper.addView(divider, LinearLayout.LayoutParams(dp(284), dp(1)))
            val peek =
                TextView(windowContext).apply {
                    text = replyText
                    setTextColor(OverlayPalette.REPLY)
                    setTextSize(TypedValue.COMPLEX_UNIT_SP, 14f)
                    setLineSpacing(dpF(2f), 1f)
                    maxLines = 2
                    ellipsize = TextUtils.TruncateAt.END
                    setPadding(dp(14), dp(8), dp(14), dp(10))
                }
            attachDrag(peek, onLongPress = { openControlsCard(peek) }) { setMode(HudMode.CARD, HudCardPage.REPLY) }
            wrapper.addView(peek, LinearLayout.LayoutParams(dp(284), LinearLayout.LayoutParams.WRAP_CONTENT))
        }
        attachDrag(mark, onLongPress = { openControlsCard(mark) }) { setMode(HudMode.CARD, HudCardPage.REPLY) }
        attachDrag(wrapper, onLongPress = { openControlsCard(wrapper) }) { setMode(HudMode.CARD, HudCardPage.REPLY) }
        return wrapper
    }

    private fun buildCard(): View {
        val cardWidth = minOf(dp(316), screenWidth() - dp(24))
        val sidePad = dp(12)
        val innerWidth = cardWidth - sidePad * 2
        val card =
            LinearLayout(windowContext).apply {
                orientation = LinearLayout.VERTICAL
                elevation = dpF(3f)
                setPadding(sidePad, dp(10), sidePad, dp(12))
                background =
                    GradientDrawable().apply {
                        setColor(OverlayPalette.SURFACE)
                        setStroke(dp(1), if (hasWarning) OverlayPalette.AMBER else OverlayPalette.BORDER)
                        cornerRadius = dpF(20f)
                    }
            }
        val header =
            LinearLayout(windowContext).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
            }
        val mark = FreefallMarkView(windowContext).apply { setPadding(dp(4), dp(4), dp(4), dp(4)) }
        header.addView(mark, LinearLayout.LayoutParams(dp(28), dp(28)))

        val title =
            TextView(windowContext).apply {
                text = if (cardPage == HudCardPage.CONTROLS) "Controls" else statusText
                setTextColor(if (hasWarning && cardPage == HudCardPage.REPLY) OverlayPalette.AMBER else OverlayPalette.TEXT)
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 14f)
                typeface = Typeface.create("sans-serif-medium", Typeface.NORMAL)
                maxLines = 1
                ellipsize = TextUtils.TruncateAt.END
                setPadding(dp(8), 0, dp(6), 0)
            }
        header.addView(title, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))

        // 36dp sliders toggle button left of collapse chevron.
        val slidersButton =
            SlidersIconButton(windowContext, active = cardPage == HudCardPage.CONTROLS).apply {
                contentDescription = if (cardPage == HudCardPage.CONTROLS) "Show reply" else "Show controls"
                setOnClickListener {
                    cardPage = if (cardPage == HudCardPage.CONTROLS) HudCardPage.REPLY else HudCardPage.CONTROLS
                    render()
                    scheduleAutoCollapse()
                }
            }
        header.addView(
            slidersButton,
            LinearLayout.LayoutParams(dp(36), dp(36)).apply { marginEnd = dp(4) },
        )

        val collapseButton =
            ChevronUpButton(windowContext).apply {
                contentDescription = "Collapse"
                setOnClickListener { collapse() }
            }
        header.addView(collapseButton, LinearLayout.LayoutParams(dp(36), dp(36)))

        attachDrag(mark, onLongPress = null) { collapse() }
        attachDrag(title, onLongPress = null) { collapse() }
        card.addView(header, LinearLayout.LayoutParams(innerWidth, LinearLayout.LayoutParams.WRAP_CONTENT))

        if (cardPage == HudCardPage.CONTROLS) {
            val controls = LinearLayout(windowContext).apply { orientation = LinearLayout.VERTICAL }
            populateControlsPage(controls, innerWidth)
            val scroll = ScrollView(windowContext).apply { addView(controls) }
            card.addView(scroll, LinearLayout.LayoutParams(innerWidth, LinearLayout.LayoutParams.WRAP_CONTENT))
        } else {
            populateReplyPage(card, innerWidth)
        }
        // Leave the header and End row accessible on short landscape displays.
        val maxHeight = (screenHeight() - statusBarHeight() - navBarHeight() - dp(24)).coerceAtLeast(dp(120))
        card.measure(
            View.MeasureSpec.makeMeasureSpec(cardWidth, View.MeasureSpec.EXACTLY),
            View.MeasureSpec.makeMeasureSpec(0, View.MeasureSpec.UNSPECIFIED),
        )
        card.layoutParams = FrameLayout.LayoutParams(cardWidth, minOf(card.measuredHeight, maxHeight))
        return card
    }

    private fun populateReplyPage(
        card: LinearLayout,
        innerWidth: Int,
    ) {
        replyText?.takeIf { it.isNotBlank() }?.let { reply ->
            val scroll = ScrollView(windowContext).apply { isVerticalScrollBarEnabled = true }
            val body =
                TextView(windowContext).apply {
                    text = reply
                    setTextColor(OverlayPalette.REPLY)
                    setTextSize(TypedValue.COMPLEX_UNIT_SP, 14f)
                    setLineSpacing(dpF(3f), 1f)
                    setPadding(dp(10), dp(8), dp(10), dp(8))
                    setOnLongClickListener {
                        copyReply()
                        true
                    }
                }
            scroll.addView(body)
            scroll.background =
                GradientDrawable().apply {
                    setColor(OverlayPalette.RAISED)
                    cornerRadius = dpF(12f)
                }
            val scrollParams =
                LinearLayout.LayoutParams(innerWidth, LinearLayout.LayoutParams.WRAP_CONTENT, 1f).apply {
                    topMargin = dp(10)
                }
            scroll.measure(
                View.MeasureSpec.makeMeasureSpec(innerWidth, View.MeasureSpec.EXACTLY),
                View.MeasureSpec.makeMeasureSpec(dp(126), View.MeasureSpec.AT_MOST),
            )
            if (scroll.measuredHeight >= dp(126)) scrollParams.height = dp(126)
            card.addView(scroll, scrollParams)
        }

        lastActionText?.takeIf { it.isNotBlank() }?.let { actionLine ->
            val actionView =
                TextView(windowContext).apply {
                    text = actionLine
                    setTextColor(OverlayPalette.MUTED)
                    setTextSize(TypedValue.COMPLEX_UNIT_SP, 12f)
                    typeface = Typeface.MONOSPACE
                    maxLines = 1
                    ellipsize = TextUtils.TruncateAt.END
                }
            card.addView(
                actionView,
                LinearLayout.LayoutParams(innerWidth, LinearLayout.LayoutParams.WRAP_CONTENT).apply {
                    topMargin = dp(8)
                },
            )
        }

        val buttons = LinearLayout(windowContext).apply { orientation = LinearLayout.HORIZONTAL }
        buttons.addView(
            cardButton(
                label = if (micActive) "Mic on" else "Mic off",
                fill = if (micActive) OverlayPalette.TOGGLE_ON_FILL else OverlayPalette.RAISED,
                border = if (micActive) OverlayPalette.TOGGLE_ON_BORDER else OverlayPalette.BORDER,
                textColor = if (micActive) OverlayPalette.TOGGLE_ON_TEXT else OverlayPalette.AMBER,
                onClick = { actions.onToggleMute() },
            ),
            buttonWeightParams(endGap = dp(6)),
        )
        buttons.addView(
            cardButton("Clear", OverlayPalette.RAISED, OverlayPalette.BORDER, OverlayPalette.TEXT) { actions.onClearInk() },
            buttonWeightParams(endGap = dp(6)),
        )
        buttons.addView(
            cardButton("Open", OverlayPalette.RAISED, OverlayPalette.BORDER, OverlayPalette.TEXT) { actions.onOpenApp() },
            buttonWeightParams(endGap = dp(6)),
        )
        buttons.addView(
            cardButton("End", OverlayPalette.STOP, OverlayPalette.STOP, Color.WHITE) { actions.onEndSession() },
            buttonWeightParams(endGap = 0),
        )
        card.addView(
            buttons,
            LinearLayout.LayoutParams(innerWidth, dp(40)).apply { topMargin = dp(12) },
        )
    }

    private fun populateControlsPage(
        card: LinearLayout,
        innerWidth: Int,
    ) {
        val current = settings()

        // 1. Reasoning effort label row
        val labelRow =
            LinearLayout(windowContext).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
            }
        labelRow.addView(
            TextView(windowContext).apply {
                setText(R.string.hud_reasoning_effort)
                setTextColor(OverlayPalette.MUTED)
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 11f)
                typeface = Typeface.create("sans-serif-medium", Typeface.BOLD)
                letterSpacing = 0.06f
            },
            LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f),
        )
        labelRow.addView(
            TextView(windowContext).apply {
                setText(R.string.hud_next_session)
                setTextColor(OverlayPalette.MUTED)
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 11f)
                typeface = Typeface.create("sans-serif-medium", Typeface.NORMAL)
            },
            LinearLayout.LayoutParams(LinearLayout.LayoutParams.WRAP_CONTENT, LinearLayout.LayoutParams.WRAP_CONTENT),
        )
        card.addView(
            labelRow,
            LinearLayout.LayoutParams(innerWidth, LinearLayout.LayoutParams.WRAP_CONTENT).apply { topMargin = dp(10) },
        )

        // 2. Five-segment effort control
        val effortRow =
            buildSegmentedControl(
                options = FreefallSettings.EFFORTS.map { it to it },
                selected = current.effort,
            ) { chosen ->
                actions.onSetEffort(chosen)
                render()
                scheduleAutoCollapse()
            }
        card.addView(
            effortRow,
            LinearLayout.LayoutParams(innerWidth, LinearLayout.LayoutParams.WRAP_CONTENT).apply {
                topMargin = dp(6)
                bottomMargin = dp(10)
            },
        )

        // 3. Toggle rows with 1dp dividers
        card.addView(dividerView(innerWidth))
        card.addView(
            buildSwitchRow("Show Skydive's taps", current.tapFeedback, innerWidth) { next ->
                actions.onSetTapFeedback(next)
                render()
                scheduleAutoCollapse()
            },
        )

        card.addView(dividerView(innerWidth))
        card.addView(
            buildSwitchRow("Show drawings", current.showInk, innerWidth) { next ->
                actions.onSetShowInk(next)
                render()
                scheduleAutoCollapse()
            },
        )

        card.addView(dividerView(innerWidth))
        val restRow =
            LinearLayout(windowContext).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
                minimumHeight = dp(44)
                setPadding(0, dp(4), 0, dp(4))
            }
        restRow.addView(
            TextView(windowContext).apply {
                setText(R.string.hud_style)
                setTextColor(OverlayPalette.TEXT)
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 14f)
                typeface = Typeface.create("sans-serif-medium", Typeface.NORMAL)
            },
            LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f),
        )
        val restPicker =
            buildSegmentedControl(
                options = OverlayRestMode.options,
                selected = current.restMode.name,
            ) { chosen ->
                actions.onSetRestMode(OverlayRestMode.valueOf(chosen))
                render()
                scheduleAutoCollapse()
            }
        restRow.addView(restPicker, LinearLayout.LayoutParams(minOf(dp(214), innerWidth - dp(48)), LinearLayout.LayoutParams.WRAP_CONTENT))
        card.addView(restRow, LinearLayout.LayoutParams(innerWidth, LinearLayout.LayoutParams.WRAP_CONTENT))

        // 4. All settings in Freefall button
        card.addView(dividerView(innerWidth))
        val allSettings =
            TextView(windowContext).apply {
                setText(R.string.hud_all_settings)
                gravity = Gravity.CENTER
                setTextColor(OverlayPalette.BLUE)
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 13f)
                typeface = Typeface.create("sans-serif-medium", Typeface.BOLD)
                setOnClickListener { actions.onOpenSettings() }
            }
        card.addView(allSettings, LinearLayout.LayoutParams(innerWidth, dp(42)))
    }

    private fun dividerView(width: Int) =
        View(windowContext).apply {
            setBackgroundColor(OverlayPalette.BORDER)
            layoutParams = LinearLayout.LayoutParams(width, dp(1))
        }

    private fun buildSegmentedControl(
        options: List<Pair<String, String>>,
        selected: String,
        onSelect: (String) -> Unit,
    ): LinearLayout {
        val container =
            LinearLayout(windowContext).apply {
                orientation = LinearLayout.HORIZONTAL
                setPadding(dp(3), dp(3), dp(3), dp(3))
                background =
                    GradientDrawable().apply {
                        setColor(SEGMENT_TRACK_FILL)
                        setStroke(dp(1), OverlayPalette.BORDER)
                        cornerRadius = dpF(12f)
                    }
            }
        options.forEachIndexed { index, (value, label) ->
            val isSelected = value == selected
            val segment =
                TextView(windowContext).apply {
                    text = label
                    gravity = Gravity.CENTER
                    setTextColor(if (isSelected) OverlayPalette.TOGGLE_ON_TEXT else OverlayPalette.MUTED)
                    setTextSize(TypedValue.COMPLEX_UNIT_SP, 12f)
                    typeface = Typeface.create("sans-serif-medium", Typeface.BOLD)
                    maxLines = 1
                    background =
                        GradientDrawable().apply {
                            setColor(if (isSelected) OverlayPalette.TOGGLE_ON_FILL else Color.TRANSPARENT)
                            cornerRadius = dpF(9f)
                        }
                    setOnClickListener { if (!isSelected) onSelect(value) }
                }
            val lp =
                LinearLayout.LayoutParams(0, dp(34), 1f).apply {
                    if (index < options.lastIndex) marginEnd = dp(2)
                }
            container.addView(segment, lp)
        }
        return container
    }

    private fun buildSwitchRow(
        label: String,
        checked: Boolean,
        innerWidth: Int,
        onToggle: (Boolean) -> Unit,
    ): LinearLayout {
        val row =
            LinearLayout(windowContext).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.CENTER_VERTICAL
                minimumHeight = dp(44)
                setOnClickListener { onToggle(!checked) }
            }
        row.addView(
            TextView(windowContext).apply {
                text = label
                setTextColor(OverlayPalette.TEXT)
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 14f)
                typeface = Typeface.create("sans-serif-medium", Typeface.NORMAL)
            },
            LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f),
        )
        val toggle = HudSwitchView(windowContext, checked)
        row.addView(toggle, LinearLayout.LayoutParams(dp(40), dp(24)))
        row.layoutParams = LinearLayout.LayoutParams(innerWidth, LinearLayout.LayoutParams.WRAP_CONTENT)
        return row
    }

    private fun buildBanner(): View {
        val bannerWidth = minOf(screenWidth() - dp(24), dp(360))
        val container =
            LinearLayout(windowContext).apply {
                orientation = LinearLayout.VERTICAL
                elevation = dpF(3f)
                setPadding(dp(16), dp(14), dp(16), dp(12))
                background =
                    GradientDrawable().apply {
                        setColor(OverlayPalette.SURFACE)
                        setStroke(dp(1), if (bannerIsError) OverlayPalette.ERROR_BORDER else OverlayPalette.BORDER)
                        cornerRadius = dpF(18f)
                    }
            }
        val titleView =
            TextView(windowContext).apply {
                text = bannerTitle
                setTextColor(if (bannerIsError) OverlayPalette.ERROR_BORDER else OverlayPalette.TEXT)
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 15f)
                typeface = Typeface.create("sans-serif-medium", Typeface.NORMAL)
            }
        container.addView(titleView, LinearLayout.LayoutParams(bannerWidth - dp(32), LinearLayout.LayoutParams.WRAP_CONTENT))

        val bodyView =
            TextView(windowContext).apply {
                text = bannerReason
                setTextColor(OverlayPalette.REPLY)
                setTextSize(TypedValue.COMPLEX_UNIT_SP, 14f)
                setLineSpacing(dpF(2f), 1f)
            }
        container.addView(
            bodyView,
            LinearLayout.LayoutParams(bannerWidth - dp(32), LinearLayout.LayoutParams.WRAP_CONTENT).apply {
                topMargin = dp(4)
            },
        )

        val row =
            LinearLayout(windowContext).apply {
                orientation = LinearLayout.HORIZONTAL
                gravity = Gravity.END
            }
        row.addView(
            cardButton("Dismiss", OverlayPalette.RAISED, OverlayPalette.BORDER, OverlayPalette.MUTED) { close() },
            LinearLayout.LayoutParams(LinearLayout.LayoutParams.WRAP_CONTENT, dp(36)).apply { marginEnd = dp(8) },
        )
        row.addView(
            cardButton("Open Freefall", OverlayPalette.TOGGLE_ON_FILL, OverlayPalette.TOGGLE_ON_BORDER, OverlayPalette.TOGGLE_ON_TEXT) {
                close()
                actions.onOpenApp()
            },
            LinearLayout.LayoutParams(LinearLayout.LayoutParams.WRAP_CONTENT, dp(36)),
        )
        container.addView(
            row,
            LinearLayout.LayoutParams(bannerWidth - dp(32), LinearLayout.LayoutParams.WRAP_CONTENT).apply {
                topMargin = dp(12)
            },
        )
        return container
    }

    private fun cardButton(
        label: String,
        fill: Int,
        border: Int,
        textColor: Int,
        onClick: () -> Unit,
    ): TextView =
        TextView(windowContext).apply {
            text = label
            gravity = Gravity.CENTER
            setTextColor(textColor)
            setTextSize(TypedValue.COMPLEX_UNIT_SP, 12f)
            typeface = Typeface.create("sans-serif-medium", Typeface.NORMAL)
            setPadding(dp(10), 0, dp(10), 0)
            background =
                GradientDrawable().apply {
                    setColor(fill)
                    setStroke(dp(1), border)
                    cornerRadius = dpF(12f)
                }
            setOnClickListener { onClick() }
        }

    private fun buttonWeightParams(endGap: Int) =
        LinearLayout.LayoutParams(0, dp(40), 1f).apply {
            marginEnd = endGap
        }

    private fun attachDrag(
        target: View,
        onLongPress: (() -> Unit)?,
        onClick: () -> Unit,
    ) {
        target.setOnClickListener { onClick() }
        var downRawX = 0f
        var downRawY = 0f
        var startX = 0
        var startY = 0
        var dragging = false
        var longPressed = false
        val longPressTask =
            Runnable {
                if (!dragging && onLongPress != null) {
                    longPressed = true
                    onLongPress()
                }
            }
        target.setOnTouchListener { _, event ->
            val p = params ?: return@setOnTouchListener false
            when (event.actionMasked) {
                MotionEvent.ACTION_DOWN -> {
                    snapAnimator?.cancel()
                    downRawX = event.rawX
                    downRawY = event.rawY
                    startX = p.x
                    startY = p.y
                    dragging = false
                    longPressed = false
                    if (onLongPress != null) {
                        handler.removeCallbacks(longPressTask)
                        handler.postDelayed(longPressTask, longPressTimeoutMs)
                    }
                    true
                }

                MotionEvent.ACTION_MOVE -> {
                    if (longPressed) return@setOnTouchListener true
                    val dx = event.rawX - downRawX
                    val dy = event.rawY - downRawY
                    if (!dragging && hypot(dx.toDouble(), dy.toDouble()) > touchSlop) {
                        dragging = true
                        handler.removeCallbacks(longPressTask)
                        userDragged = true
                        displacedHomeY = null
                        handler.removeCallbacks(returnHomeRunnable)
                        cancelTuck()
                    }
                    if (dragging) {
                        val rootW = root?.width ?: dp(44)
                        val rootH = root?.height ?: dp(44)
                        val topBound = statusBarHeight() + dp(8)
                        val bottomBound = (screenHeight() - navBarHeight() - dp(8) - rootH).coerceAtLeast(topBound)
                        p.x = (startX + dx).roundToInt().coerceIn(0, (screenWidth() - rootW).coerceAtLeast(0))
                        p.y = (startY + dy).roundToInt().coerceIn(topBound, bottomBound)
                        applyLayout()
                    }
                    true
                }

                MotionEvent.ACTION_UP -> {
                    handler.removeCallbacks(longPressTask)
                    if (longPressed) {
                        true
                    } else if (dragging) {
                        snapToNearestEdge()
                        scheduleAutoCollapse()
                        true
                    } else {
                        target.performClick()
                        true
                    }
                }

                MotionEvent.ACTION_CANCEL -> {
                    handler.removeCallbacks(longPressTask)
                    if (dragging) snapToNearestEdge()
                    true
                }

                else -> {
                    false
                }
            }
        }
    }

    private fun snapToNearestEdge() {
        val p = params ?: return
        val sw = screenWidth()
        val rootW = root?.width?.takeIf { it > 0 } ?: dp(44)
        val rootH = root?.height?.takeIf { it > 0 } ?: dp(44)
        val edge = dp(8)
        dockRight = (p.x + rootW / 2) >= sw / 2
        val targetX = if (dockRight) (sw - edge - rootW).coerceAtLeast(edge) else edge
        val topBound = statusBarHeight() + dp(8)
        val availableY = (screenHeight() - navBarHeight() - dp(8) - rootH - topBound).coerceAtLeast(1)
        yFraction = ((p.y - topBound).toFloat() / availableY).coerceIn(0f, 1f)
        savePosition(isLandscape(), dockRight, yFraction)

        val startX = p.x
        snapAnimator?.cancel()
        snapAnimator =
            ValueAnimator.ofInt(startX, targetX).apply {
                duration = 240L
                interpolator = DecelerateInterpolator()
                addUpdateListener { anim ->
                    p.x = anim.animatedValue as Int
                    applyLayout()
                }
                start()
            }
    }

    private fun animateY(targetY: Int) {
        val p = params ?: return
        val startY = p.y
        if (startY == targetY) return
        snapAnimator?.cancel()
        snapAnimator =
            ValueAnimator.ofInt(startY, targetY).apply {
                duration = 240L
                interpolator = DecelerateInterpolator()
                addUpdateListener { anim ->
                    p.y = anim.animatedValue as Int
                    applyLayout()
                }
                start()
            }
    }

    private fun pickInitialSlot(detail: ScreenDetail) {
        val sw = screenWidth()
        val sh = screenHeight()
        val pillW = if (settings().restMode == OverlayRestMode.MINIMAL) dp(52) else dp(240)
        val pillH = dp(52)
        val edge = dp(8)
        val candidates =
            listOf(
                true to 0.04f,
                true to 0.25f,
                false to 0.25f,
                true to 0.40f,
                false to 0.40f,
                true to 0.60f,
                false to 0.60f,
            )
        var bestScore = Int.MAX_VALUE
        var best = candidates.first()
        val topBound = statusBarHeight() + dp(8)
        val avail = (sh - navBarHeight() - dp(8) - pillH - topBound).coerceAtLeast(1)
        for ((right, frac) in candidates) {
            val left = if (right) (sw - edge - pillW).coerceAtLeast(0) else edge
            val top = topBound + (avail * frac).roundToInt()
            val score = detail.count(left, top, left + pillW, top + pillH)
            if (score < bestScore) {
                bestScore = score
                best = right to frac
            }
        }
        dockRight = best.first
        yFraction = best.second
    }

    private fun restorePosition() {
        val saved = loadPosition(isLandscape())
        dockRight = saved?.first ?: true
        yFraction = saved?.second ?: 0.14f
        userDragged = saved != null
    }

    private fun scheduleAutoCollapse() {
        cancelTuck()
        if (root?.touching == true) return
        when (mode) {
            HudMode.PILL -> {
                if (canTuckToBead()) handler.postDelayed(tuckRunnable, PILL_TUCK_MS)
            }

            HudMode.PEEK -> {
                handler.postDelayed(tuckRunnable, PEEK_HIDE_MS)
            }

            HudMode.CARD -> {
                handler.postDelayed(tuckRunnable, CARD_HIDE_MS)
            }

            HudMode.BEAD, HudMode.BANNER -> {
                Unit
            }
        }
    }

    private fun canTuckToBead() = settings().restMode == OverlayRestMode.BEAD && tone != HudTone.ACTING && !hasWarning

    private fun cancelTuck() = handler.removeCallbacks(tuckRunnable)

    private fun cancelTimers() {
        handler.removeCallbacks(tuckRunnable)
        handler.removeCallbacks(returnHomeRunnable)
        handler.removeCallbacks(dismissBannerRunnable)
    }

    private fun applyLayout() {
        val v = root ?: return
        val p = params ?: return
        runCatching { manager.updateViewLayout(v, p) }
        actions.onBoundsChanged()
    }

    private fun copyReply() {
        val text = replyText?.takeIf { it.isNotBlank() } ?: return
        val clipboard = windowContext.getSystemService(ClipboardManager::class.java) ?: return
        clipboard.setPrimaryClip(ClipData.newPlainText("Freefall reply", text))
        Toast.makeText(windowContext, "Copied reply", Toast.LENGTH_SHORT).show()
    }

    private fun stateAccentColor(): Int =
        when (tone) {
            HudTone.LISTENING -> OverlayPalette.BLUE
            HudTone.ACTING -> OverlayPalette.ORANGE
            HudTone.MUTED_OR_WARN -> OverlayPalette.AMBER
            HudTone.ERROR -> OverlayPalette.ERROR_BORDER
        }

    private fun screenWidth() = windowContext.resources.displayMetrics.widthPixels

    private fun screenHeight() = windowContext.resources.displayMetrics.heightPixels

    private fun isLandscape() = windowContext.resources.configuration.orientation == Configuration.ORIENTATION_LANDSCAPE

    @SuppressLint("DiscouragedApi", "InternalInsetResource")
    private fun statusBarHeight(): Int {
        val id = windowContext.resources.getIdentifier("status_bar_height", "dimen", "android")
        return if (id > 0) windowContext.resources.getDimensionPixelSize(id) else dp(28)
    }

    @SuppressLint("DiscouragedApi", "InternalInsetResource")
    private fun navBarHeight(): Int {
        val id = windowContext.resources.getIdentifier("navigation_bar_height", "dimen", "android")
        return if (id > 0) windowContext.resources.getDimensionPixelSize(id) else dp(24)
    }

    private fun dp(value: Int) = (value * density).roundToInt()

    private fun dpF(value: Float) = value * density

    private inner class HudRootView(
        context: Context,
    ) : FrameLayout(context) {
        var touching = false
        var refreshOnRelease = false
        private val finishTouch =
            Runnable {
                touching = false
                if (root !== this) return@Runnable
                if (refreshOnRelease) {
                    refreshOnRelease = false
                    render()
                }
                scheduleAutoCollapse()
            }

        init {
            val pad = dp(4)
            setPadding(pad, pad, pad, pad)
            clipToPadding = false
            clipChildren = false
        }

        override fun onConfigurationChanged(newConfig: Configuration) {
            super.onConfigurationChanged(newConfig)
            post {
                if (root !== this) return@post
                snapAnimator?.cancel()
                this@FreefallHudOverlay.handler.removeCallbacks(returnHomeRunnable)
                displacedHomeY = null
                restorePosition()
                render()
            }
        }

        override fun dispatchTouchEvent(ev: MotionEvent): Boolean {
            val action = ev.actionMasked
            if (action == MotionEvent.ACTION_DOWN) {
                removeCallbacks(finishTouch)
                touching = true
                cancelTuck()
            }
            val handled = super.dispatchTouchEvent(ev)
            if (action == MotionEvent.ACTION_UP || action == MotionEvent.ACTION_CANCEL || (action == MotionEvent.ACTION_DOWN && !handled)) {
                // Android posts button clicks from ACTION_UP. Let them run before rebuilding the card.
                post(finishTouch)
            }
            return handled
        }

        override fun onTouchEvent(event: MotionEvent): Boolean {
            if (event.actionMasked == MotionEvent.ACTION_OUTSIDE && mode == HudMode.CARD) {
                collapse()
                return true
            }
            return super.onTouchEvent(event)
        }
    }

    private class HudSwitchView(
        context: Context,
        private val checked: Boolean,
    ) : View(context) {
        private val density = resources.displayMetrics.density
        private val paint = Paint(Paint.ANTI_ALIAS_FLAG)
        private val rect = RectF()

        override fun onDraw(canvas: Canvas) {
            val w = width.toFloat()
            val h = height.toFloat()
            val stroke = 1.5f * density
            rect.set(stroke / 2f, stroke / 2f, w - stroke / 2f, h - stroke / 2f)
            val radius = h / 2f

            paint.style = Paint.Style.FILL
            paint.color = if (checked) OverlayPalette.BLUE else OverlayPalette.RAISED
            canvas.drawRoundRect(rect, radius, radius, paint)

            paint.style = Paint.Style.STROKE
            paint.strokeWidth = stroke
            paint.color = if (checked) OverlayPalette.BLUE else SWITCH_OFF_BORDER
            canvas.drawRoundRect(rect, radius, radius, paint)

            val knobDiameter = (if (checked) 18f else 12f) * density
            val knobRadius = knobDiameter / 2f
            val cy = h / 2f
            val cx = if (checked) w - 3f * density - knobRadius else 6f * density + knobRadius
            paint.style = Paint.Style.FILL
            paint.color = if (checked) SWITCH_ON_KNOB else SWITCH_OFF_KNOB
            canvas.drawCircle(cx, cy, knobRadius, paint)
        }
    }

    private class SlidersIconButton(
        context: Context,
        private val active: Boolean,
    ) : View(context) {
        private val density = resources.displayMetrics.density
        private val bgPaint = Paint(Paint.ANTI_ALIAS_FLAG)
        private val strokePaint =
            Paint(Paint.ANTI_ALIAS_FLAG).apply {
                style = Paint.Style.STROKE
                strokeCap = Paint.Cap.ROUND
            }
        private val dotPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply { style = Paint.Style.FILL }

        override fun onDraw(canvas: Canvas) {
            val cx = width / 2f
            val cy = height / 2f
            if (active) {
                bgPaint.color = OverlayPalette.TOGGLE_ON_FILL
                canvas.drawCircle(cx, cy, minOf(width, height) / 2f - density, bgPaint)
            }
            val color = if (active) OverlayPalette.TOGGLE_ON_TEXT else OverlayPalette.MUTED
            strokePaint.color = color
            strokePaint.strokeWidth = 1.8f * density
            dotPaint.color = color
            val left = cx - 7.5f * density
            val right = cx + 7.5f * density
            val ys = floatArrayOf(cy - 5f * density, cy, cy + 5f * density)
            val knobs = floatArrayOf(cx - 2.5f * density, cx + 3f * density, cx - 1f * density)
            for (i in 0..2) {
                canvas.drawLine(left, ys[i], right, ys[i], strokePaint)
                canvas.drawCircle(knobs[i], ys[i], 2.2f * density, dotPaint)
            }
        }
    }

    private class ChevronUpButton(
        context: Context,
    ) : View(context) {
        private val density = resources.displayMetrics.density
        private val pen =
            Paint(Paint.ANTI_ALIAS_FLAG).apply {
                style = Paint.Style.STROKE
                strokeCap = Paint.Cap.ROUND
                strokeJoin = Paint.Join.ROUND
                color = OverlayPalette.MUTED
            }

        override fun onDraw(canvas: Canvas) {
            val cx = width / 2f
            val cy = height / 2f
            pen.strokeWidth = 1.9f * density
            val dx = 5.5f * density
            val dy = 2.8f * density
            canvas.drawLine(cx - dx, cy + dy, cx, cy - dy, pen)
            canvas.drawLine(cx, cy - dy, cx + dx, cy + dy, pen)
        }
    }

    private class WaveformButton(
        context: Context,
    ) : View(context) {
        private val pen = Paint(Paint.ANTI_ALIAS_FLAG).apply { strokeCap = Paint.Cap.ROUND }
        private val samples = FloatArray(5)
        private var levelSource: (() -> Float)? = null
        private var currentTone = HudTone.LISTENING

        fun update(
            source: (() -> Float)?,
            tone: HudTone,
        ) {
            levelSource = source
            currentTone = tone
            invalidate()
        }

        private val tick = Runnable { invalidate() }

        override fun onDetachedFromWindow() {
            removeCallbacks(tick)
            super.onDetachedFromWindow()
        }

        override fun onDraw(canvas: Canvas) {
            removeCallbacks(tick)
            val cx = width / 2f
            val cy = height / 2f
            val source = levelSource
            if (source == null) {
                pen.style = Paint.Style.FILL
                pen.color = OverlayPalette.AMBER
                val r = minOf(width, height) * 0.13f
                canvas.drawCircle(cx, cy, r, pen)
                return
            }
            val raw = source()
            val sample = if (raw < 0.01f) 0f else raw
            samples.copyInto(samples, 0, 1, samples.size)
            samples[samples.lastIndex] = sample
            val barAreaW = width * 0.54f
            val startX = (width - barAreaW) / 2f
            pen.style = Paint.Style.STROKE
            pen.strokeWidth = width * 0.075f
            pen.color = if (currentTone == HudTone.ACTING) OverlayPalette.ORANGE else OverlayPalette.BLUE
            var active = false
            for (i in samples.indices) {
                if (samples[i] >= 0.01f) active = true
                val x = startX + barAreaW * (i + 0.5f) / samples.size
                val half = height * (0.05f + samples[i] * 0.22f)
                canvas.drawLine(x, cy - half, x, cy + half, pen)
            }
            postDelayed(tick, if (active) 80L else 250L)
        }
    }

    private class StopCircleButton(
        context: Context,
    ) : View(context) {
        private val circlePaint = Paint(Paint.ANTI_ALIAS_FLAG).apply { color = OverlayPalette.STOP }
        private val squarePaint = Paint(Paint.ANTI_ALIAS_FLAG).apply { color = Color.WHITE }

        override fun onDraw(canvas: Canvas) {
            val cx = width / 2f
            val cy = height / 2f
            val radius = minOf(width, height) / 2f
            canvas.drawCircle(cx, cy, radius, circlePaint)
            val half = radius * 0.31f
            val r = half * 0.35f
            canvas.drawRoundRect(cx - half, cy - half, cx + half, cy + half, r, r, squarePaint)
        }
    }

    private suspend fun awaitFrames(count: Int) {
        repeat(count) {
            suspendCancellableCoroutine<Unit> { cont ->
                val callback = Choreographer.FrameCallback { if (cont.isActive) cont.resume(Unit) }
                Choreographer.getInstance().postFrameCallback(callback)
                cont.invokeOnCancellation { Choreographer.getInstance().removeFrameCallback(callback) }
            }
        }
    }

    private companion object {
        const val PILL_TUCK_MS = 4_000L
        const val PEEK_HIDE_MS = 6_000L
        const val CARD_HIDE_MS = 12_000L
        const val RETURN_HOME_MS = 1_900L
        const val BANNER_INFO_MS = 5_000L
        const val SEGMENT_TRACK_FILL = 0xFF081120.toInt()
        const val SWITCH_OFF_BORDER = 0xFF4A5D7E.toInt()
        const val SWITCH_OFF_KNOB = 0xFF7F92B0.toInt()
        const val SWITCH_ON_KNOB = 0xFF04214A.toInt()

        fun segmentIntersectsRect(
            x0: Int,
            y0: Int,
            x1: Int,
            y1: Int,
            rect: Rect,
        ): Boolean {
            if (rect.contains(x0, y0) || rect.contains(x1, y1)) return true
            val steps = 8
            for (i in 1 until steps) {
                val x = x0 + (x1 - x0) * i / steps
                val y = y0 + (y1 - y0) * i / steps
                if (rect.contains(x, y)) return true
            }
            return false
        }
    }
}
