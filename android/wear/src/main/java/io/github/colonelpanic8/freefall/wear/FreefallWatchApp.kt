package io.github.colonelpanic8.freefall.wear

import androidx.annotation.DrawableRes
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.wear.compose.foundation.requestFocusOnHierarchyActive
import androidx.wear.compose.foundation.rotary.RotaryScrollableDefaults
import androidx.wear.compose.foundation.rotary.rotaryScrollable
import androidx.wear.compose.material3.AppScaffold
import androidx.wear.compose.material3.ColorScheme
import androidx.wear.compose.material3.Icon
import androidx.wear.compose.material3.IconButton
import androidx.wear.compose.material3.IconButtonDefaults
import androidx.wear.compose.material3.MaterialTheme
import androidx.wear.compose.material3.ScreenScaffold
import androidx.wear.compose.material3.Text
import io.github.colonelpanic8.freefall.watch.WatchSession
import kotlinx.coroutines.delay

internal val Colors =
    ColorScheme(
        primary = Color(0xFF73B4FF),
        onPrimary = Color(0xFF04214A),
        tertiary = Color(0xFFFF702D),
        onSurface = Color(0xFFECF1F9),
        onSurfaceVariant = Color(0xFF96A4BA),
        outlineVariant = Color(0xFF344157),
        error = Color(0xFFFF8C8C),
    )

private const val KEEP_AWAKE_MILLIS = 60_000L

@Composable
internal fun FreefallWatchApp(
    client: PhoneClient,
    onListen: () -> Unit,
    onShowScreen: () -> Unit,
) {
    val state by client.state.collectAsStateWithLifecycle()
    val speaking by client.speaking.collectAsStateWithLifecycle()
    KeepAwake(state, speaking)
    Haptics(state)
    MaterialTheme(colorScheme = Colors) {
        AppScaffold { Conversation(client, state, speaking, onListen, onShowScreen) }
    }
}

/** Android silences the microphone once the watch goes dark, so stay on while the conversation is moving. */
@Composable
internal fun KeepAwake(vararg activity: Any) {
    val view = LocalView.current
    LaunchedEffect(*activity) {
        view.keepScreenOn = true
        delay(KEEP_AWAKE_MILLIS)
        view.keepScreenOn = false
    }
    DisposableEffect(view) { onDispose { view.keepScreenOn = false } }
}

@Composable
private fun Haptics(state: WatchUiState) {
    val haptics = LocalHapticFeedback.current
    val session = state.session
    var previous by remember { mutableStateOf(session) }
    LaunchedEffect(session.phase, session.replyId) {
        val ready = previous.phase == WatchSession.Phase.CONNECTING && session.phase == WatchSession.Phase.LISTENING
        val replied = session.replyId > previous.replyId && !state.spokenReplies
        val ended = previous.active && !session.active
        previous = session
        when {
            ended -> haptics.performHapticFeedback(HapticFeedbackType.Reject)
            ready || replied -> haptics.performHapticFeedback(HapticFeedbackType.Confirm)
        }
    }
}

/** What the center of the watch shows: a reply, a problem, or the mark. */
@Composable
private fun rememberReply(session: WatchSession): String? {
    var hidden by remember { mutableLongStateOf(0L) }
    var seen by remember { mutableLongStateOf(session.replyId) }
    LaunchedEffect(session.phase, session.replyId) {
        // The last reply is out of date once Skydive starts on the next request.
        if (session.phase == WatchSession.Phase.WORKING && session.replyId == seen) hidden = session.replyId
        seen = session.replyId
    }
    return session.reply.takeIf { session.replyId != hidden }
}

@Composable
private fun Conversation(
    client: PhoneClient,
    state: WatchUiState,
    speaking: Boolean,
    onListen: () -> Unit,
    onShowScreen: () -> Unit,
) {
    val session = state.session
    val engaged = session.active || state.starting
    val problem = state.problem ?: session.problem
    val body = problem ?: rememberReply(session)
    val busy = session.phase == WatchSession.Phase.WORKING
    val canTalk = !session.active || session.hearsWatch
    val scroll = rememberScrollState()
    val focus = remember { FocusRequester() }
    LaunchedEffect(session.replyId, problem) { scroll.scrollTo(0) }
    ScreenScaffold(scrollState = scroll, scrollIndicator = {}) {
        BoxWithConstraints(
            Modifier
                .fillMaxSize()
                .clickable(
                    interactionSource = null,
                    indication = null,
                    enabled = canTalk,
                    onClickLabel = if (state.listening) "Stop listening" else "Talk",
                    onClick = if (state.listening) client::stopListening else onListen,
                ),
        ) {
            val screen = maxHeight
            Column(
                modifier =
                    Modifier
                        .fillMaxSize()
                        .requestFocusOnHierarchyActive()
                        .rotaryScrollable(RotaryScrollableDefaults.behavior(scroll), focus)
                        .verticalScroll(scroll)
                        .heightIn(min = screen)
                        .padding(top = screen * if (body == null) MARK_CENTER + MARK_SIZE / 2 + 0.03f else 0.21f, bottom = screen * 0.11f),
                verticalArrangement = Arrangement.SpaceBetween,
                horizontalAlignment = Alignment.CenterHorizontally,
            ) {
                if (body != null) {
                    Box(Modifier.heightIn(min = screen * 0.33f), contentAlignment = Alignment.Center) {
                        Body(
                            body,
                            isProblem = problem != null,
                            inset =
                                screen * if (body.length <= SHORT_REPLY || problem != null) 0.14f else 0.17f,
                        )
                    }
                }
                Column(horizontalAlignment = Alignment.CenterHorizontally) {
                    Text(
                        text = status(state, speaking, problem != null),
                        modifier = Modifier.padding(horizontal = screen * 0.17f, vertical = 4.dp),
                        textAlign = TextAlign.Center,
                        maxLines = 2,
                        overflow = TextOverflow.Ellipsis,
                        style = if (body == null) MaterialTheme.typography.titleMedium else MaterialTheme.typography.labelMedium,
                        color = if (body == null) Colors.onSurface else Colors.onSurfaceVariant,
                    )
                    if (body != null) Controls(client, state, speaking, onShowScreen)
                }
                if (body == null) Controls(client, state, speaking, onShowScreen)
            }
        }
        val levels = client.levels.collectAsStateWithLifecycle()
        Dial(
            levels = { levels.value },
            live = state.listening && !speaking,
            engaged = engaged,
            working = busy || state.starting || session.phase == WatchSession.Phase.CONNECTING,
            showMark = body == null,
            progress = {
                if (body != null &&
                    scroll.maxValue > scroll.viewportSize / 6
                ) {
                    scroll.value / scroll.maxValue.toFloat()
                } else {
                    null
                }
            },
        )
    }
}

@Composable
private fun Body(
    text: String,
    isProblem: Boolean,
    inset: Dp,
) {
    val short = text.length <= SHORT_REPLY
    Text(
        text = text,
        modifier = Modifier.padding(horizontal = inset),
        textAlign = if (short || isProblem) TextAlign.Center else TextAlign.Start,
        style =
            when {
                isProblem -> MaterialTheme.typography.bodyMedium
                short -> MaterialTheme.typography.titleLarge
                else -> MaterialTheme.typography.bodyLarge
            },
        color = if (isProblem) Colors.error else Colors.onSurface,
    )
}

/** Follows the curve of the watch, so the middle button sits lowest. */
@Composable
private fun Controls(
    client: PhoneClient,
    state: WatchUiState,
    speaking: Boolean,
    onShowScreen: () -> Unit,
) {
    val session = state.session
    Row(horizontalArrangement = Arrangement.spacedBy(2.dp)) {
        val middle = session.active || state.starting
        if (session.hasScreen) {
            Action(R.drawable.ic_screen, "Show phone screen", onShowScreen)
        } else if (middle) {
            Spacer(Modifier.size(BUTTON))
        }
        if (speaking || session.canInterrupt) {
            Action(R.drawable.ic_stop, "Interrupt", client::interrupt, Modifier.padding(top = 8.dp), primary = true)
        } else if (middle) {
            Action(R.drawable.ic_close, "End session", client::end, Modifier.padding(top = 8.dp))
        }
        Action(
            icon = if (state.spokenReplies) R.drawable.ic_volume_on else R.drawable.ic_volume_off,
            label = if (state.spokenReplies) "Stop reading replies aloud" else "Read replies aloud",
            onClick = { client.setSpokenReplies(!state.spokenReplies) },
            modifier = if (middle) Modifier else Modifier.padding(top = 8.dp),
        )
    }
}

@Composable
private fun Action(
    @DrawableRes icon: Int,
    label: String,
    onClick: () -> Unit,
    modifier: Modifier = Modifier,
    primary: Boolean = false,
) {
    IconButton(
        onClick = onClick,
        modifier = modifier.size(BUTTON),
        colors =
            if (primary) {
                IconButtonDefaults.filledIconButtonColors()
            } else {
                IconButtonDefaults.iconButtonColors(contentColor = Colors.onSurfaceVariant)
            },
    ) { Icon(painterResource(icon), contentDescription = label, modifier = Modifier.size(22.dp)) }
}

private fun status(
    state: WatchUiState,
    speaking: Boolean,
    failed: Boolean,
): String {
    val session = state.session
    return when {
        speaking -> "Speaking"

        // Speech is kept while the phone connects, so there is no need to wait.
        state.starting || session.phase == WatchSession.Phase.CONNECTING -> if (state.listening) "Go ahead" else "Connecting"

        session.phase == WatchSession.Phase.WORKING -> session.status ?: "Working"

        session.active && !session.hearsWatch -> session.status ?: "Listening on your phone"

        session.active -> session.status ?: if (state.listening) "Listening" else "Tap to talk"

        failed -> "Tap to try again"

        else -> "Tap to ask"
    }
}

/** Replies this short are set larger, to be read at a glance. */
private const val SHORT_REPLY = 60

private val BUTTON = 40.dp
