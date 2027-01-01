package io.github.colonelpanic8.freefall.skydive

import io.github.colonelpanic8.freefall.auth.obj
import io.github.colonelpanic8.freefall.auth.str
import io.github.colonelpanic8.freefall.data.LogLevel
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Deferred
import kotlinx.coroutines.Job
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.async
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.channels.ClosedReceiveChannelException
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.selects.select
import kotlinx.coroutines.supervisorScope
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonArray
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.longOrNull
import kotlinx.serialization.json.put
import java.util.UUID

enum class SessionPhase(
    val notice: String? = null,
) {
    CONNECTING,
    LISTENING,
    ACTING,
    THINKING,
    NEW_CONVERSATION("New conversation"),
    TURN_ENDED("Turn ended"),
    SERVICE_ERROR("Skydive error"),
}

enum class SessionOutcome {
    COMPLETED,
    CANCELLED,
    FAILED,
    UNKNOWN,
}

data class PhoneActionStep(
    val number: Int,
    val kind: String,
    val detail: String,
    val status: String,
    val durationMs: Long = 0L,
    val backend: String = "",
)

data class SessionProgress(
    val phase: SessionPhase,
    val statusLine: String,
    val latestReply: String? = null,
    val steps: List<PhoneActionStep> = emptyList(),
    val effects: Int = 0,
)

data class SessionResult(
    val outcome: SessionOutcome,
    val summary: String,
    val effects: Int,
    val steps: List<PhoneActionStep>,
    val latestReply: String? = null,
    val refusals: Map<String, Int> = emptyMap(),
)

/** Why a command never reached the screen. Skydive receives [code] and can explain it to the user. */
internal enum class Refusal(
    val message: String,
) {
    SCREEN_CONTROL_PAUSED("Freefall is open, so screen control is paused"),
    SCREEN_CHANGED_LOOK_AGAIN("the screen changed after Skydive chose it"),
    NEW_USER_MESSAGE_PENDING("Skydive has not received your latest message yet"),
    SAFETY_CHECK_PENDING("Skydive has not finished its safety check"),
    EARLIER_COMMAND_FAILED("an earlier action failed"),
    UNSUPPORTED_ACTION("Freefall cannot perform it"),
    ;

    val code = name.lowercase()
}

/**
 * Runs one live Skydive session: stays open for spoken and typed follow-ups until the user,
 * the model (`hangup`), or the service ends it. Screen capture runs concurrently with command delivery.
 */
class SkydiveAgent(
    private val session: SkydiveSession,
    private val nanoTime: () -> Long = System::nanoTime,
    private val log: (LogLevel, String) -> Unit = { _, _ -> },
) {
    private val control = Any()

    private data class Correction(
        val revision: Long,
        val text: String,
    )

    private val corrections = Channel<Correction>(Channel.UNLIMITED)
    private var exchange: Job? = null

    @Volatile private var interrupted = false
    private var interruptedRevision = 0L
    private var execution: Job? = null

    @Volatile var isStopped = false
        private set

    @Volatile var revision = 0L
        private set

    private val steps = mutableListOf<PhoneActionStep>()
    var effects = 0
        private set

    private val device get() = if (session.television) "TV" else "phone"
    private val inputSummary get() = if (effects == 1) "1 $device input" else "$effects $device inputs"
    private val idle get() = session.microphoneProblem?.let { "Watching the screen. $it" } ?: "Listening and watching"
    private var uncertain = false
    private var uncertainReason: String? = null
    private val acknowledged = mutableMapOf<String, JsonObject>()
    private val pending = mutableSetOf<String>()
    private var sentRevision = 0L
    private var checking = false
    private var unsupported = 0
    private var serviceLabels = 0
    private var answers = 0
    private var drawings = 0
    private var skippedDrawings = 0
    private var latestReply: String? = null
    private var startNanos = 0L
    private var lastInputMillis = 0L
    private val refusals = sortedMapOf<String, Int>()
    private var lastPhase = SessionPhase.CONNECTING
    private var lastMessage = ""
    private var lastVisibleSince: Long? = null

    @Volatile private var connected = false
    private lateinit var commands: SkydiveCommands
    private lateinit var report: (SessionProgress) -> Unit

    fun sendFollowUp(text: String) {
        require(text.isNotBlank())
        synchronized(control) {
            if (isStopped) return
            revision++
            corrections.trySend(Correction(revision, text))
        }
    }

    /** The protocol has no voice turn ID. Only a fresh peer can safely accept more commands. */
    fun interruptCurrentWork() {
        val old =
            synchronized(control) {
                val job = exchange ?: return
                if (isStopped || interrupted) return
                interrupted = true
                interruptedRevision = revision
                while (corrections.tryReceive().isSuccess) {
                    // Drop messages belonging to the interrupted conversation.
                }
                job
            }
        session.interrupt()
        old.cancel()
    }

    fun cancel() {
        synchronized(control) {
            isStopped = true
            execution?.cancel()
        }
    }

    suspend fun run(
        goal: String,
        onProgress: (SessionProgress) -> Unit,
    ): SessionResult =
        supervisorScope {
            val work =
                async(start = CoroutineStart.LAZY) {
                    report = onProgress
                    startNanos = nanoTime()
                    progress(SessionPhase.CONNECTING, "Connecting to the $device screen…")
                    runExchanges(goal)
                }
            synchronized(control) {
                check(execution == null)
                execution = work
                if (isStopped) work.cancel()
            }
            try {
                val result = awaitResult(work)
                if (connected && !isStopped) {
                    withTimeoutOrNull(SHUTDOWN_TIMEOUT_MILLIS) {
                        try {
                            session.showStopReason(result.summary, isError = result.outcome != SessionOutcome.COMPLETED)
                        } catch (error: CancellationException) {
                            throw error
                        } catch (_: Exception) {
                            log(LogLevel.WARNING, "Could not display the session end notice")
                        }
                    }
                }
                result
            } finally {
                corrections.close()
                withContext(NonCancellable) {
                    withTimeoutOrNull(SHUTDOWN_TIMEOUT_MILLIS) { work.cancelAndJoin() }
                    withTimeoutOrNull(SHUTDOWN_TIMEOUT_MILLIS) { session.close() }
                }
            }
        }

    private suspend fun awaitResult(work: Deferred<SessionResult>): SessionResult =
        try {
            work.await()
        } catch (_: CancellationException) {
            currentCoroutineContext().ensureActive()
            when {
                !isStopped -> failure("The Skydive connection timed out.")
                connected -> result(SessionOutcome.COMPLETED, "Session ended after $inputSummary.")
                else -> result(SessionOutcome.CANCELLED, "Stopped Freefall.")
            }
        } catch (_: SkydiveDisconnected) {
            disconnected()
        } catch (_: ClosedReceiveChannelException) {
            disconnected()
        } catch (error: SkydiveFailure) {
            failure(checkNotNull(error.message))
        } catch (_: Exception) {
            failure("The Skydive screen connection failed. Check the network and screen control setup.")
        }

    private suspend fun runExchanges(goal: String): SessionResult {
        var display = session.connect(goal)
        while (true) {
            commands = SkydiveCommands(display, session.supportsPinch, session.television)
            connected = true
            try {
                return receiveCommands(afterInterrupt = interrupted)
            } catch (cancelled: CancellationException) {
                currentCoroutineContext().ensureActive()
                if (!interrupted) throw cancelled
            } finally {
                synchronized(control) { exchange = null }
                commands.releaseModifiers()
                commands.discardDrag()
            }
            pending.clear()
            acknowledged.clear()
            checking = false
            sentRevision = interruptedRevision
            latestReply = null
            answers = 0
            unsupported = 0
            lastVisibleSince = null
            lastInputMillis = 0
            progress(SessionPhase.CONNECTING, "Interrupted. Starting a new conversation…")
            display = session.reconnect()
        }
    }

    private suspend fun receiveCommands(afterInterrupt: Boolean): SessionResult =
        coroutineScope {
            val job = checkNotNull(coroutineContext[Job])
            synchronized(control) {
                interrupted = false
                exchange = job
            }
            if (afterInterrupt) {
                progress(SessionPhase.NEW_CONVERSATION, "Started a new conversation. Repeat any instructions you still need.")
            } else {
                progress(SessionPhase.LISTENING, idle)
            }
            val video =
                launch {
                    session.stream()
                    throw SkydiveFailure("Freefall stopped receiving screen frames.")
                }
            try {
                var terminal: SessionResult? = null
                while (terminal == null) {
                    currentCoroutineContext().ensureActive()
                    terminal =
                        select {
                            corrections.onReceive { correction ->
                                steer(correction)
                                null
                            }
                            session.events.onReceive { receive(Json.parseToJsonElement(it).jsonObject) }
                        }
                }
                terminal
            } finally {
                video.cancel()
            }
        }

    private fun result(
        outcome: SessionOutcome,
        summary: String,
    ) = if (uncertain) {
        SessionResult(
            SessionOutcome.UNKNOWN,
            uncertainReason ?: "Freefall lost the result of a $device input. Check the screen before retrying.",
            effects,
            steps.toList(),
            latestReply,
            refusals.toMap(),
        )
    } else if (outcome == SessionOutcome.COMPLETED && effects == 0 && answers == 0 && serviceLabels == 0 && drawings == 0) {
        val detail =
            session.streamProblem?.let { "$it." } ?: if (skippedDrawings > 0) "No drawings could be shown." else "No reply received."
        SessionResult(outcome, "$summary $detail", effects, steps.toList(), latestReply, refusals.toMap())
    } else {
        SessionResult(outcome, summary, effects, steps.toList(), latestReply, refusals.toMap())
    }

    private fun failure(reason: String) =
        result(
            SessionOutcome.FAILED,
            if (effects > 0) "$reason Earlier inputs ($effects) may have changed the $device." else reason,
        )

    private fun disconnected(event: JsonObject? = null): SessionResult {
        if (event == null) return failure("Lost the connection to Skydive. Start a new session to continue.")
        val reason = event.code("reason")
        val summary = "Skydive closed the session" + reason?.let { " ($it)" }.orEmpty()
        return when {
            reason == "idle_timeout" -> failure("The idle session timed out. Start a new session to continue.")
            reason == "timeout" || reason?.endsWith("_timeout") == true -> failure("The Skydive session timed out ($reason).")
            reason?.removeSuffix("_exceeded")?.endsWith("_limit") == true -> failure("Skydive reached a limit ($reason).")
            reason == "error" || reason?.endsWith("_error") == true -> failure("$summary.")
            else -> result(SessionOutcome.COMPLETED, "$summary after $inputSummary.")
        }
    }

    private fun JsonObject.code(vararg keys: String): String? {
        val source = obj("error") ?: this
        return keys.firstNotNullOfOrNull { key -> source.str(key)?.takeIf { (key != "type" || it != "error") && CODE.matches(it) } }
    }

    private fun progress(
        phase: SessionPhase,
        message: String,
    ) {
        lastPhase = phase
        lastMessage = message
        report(SessionProgress(phase, message, latestReply, steps.toList(), effects))
    }

    private fun uptimeMillis() = nanoTime() / 1_000_000

    private fun send(
        type: String,
        fields: kotlinx.serialization.json.JsonObjectBuilder.() -> Unit,
    ): String {
        val eventId = "evt_" + UUID.randomUUID().toString().replace("-", "")
        val event =
            buildJsonObject {
                put("event_id", eventId)
                put("type", type)
                fields()
            }.toString()
        if (event.toByteArray().size > 65536) throw SkydiveFailure("The Skydive message exceeded its 64 KiB protocol limit.")
        if (!session.send(event)) throw SkydiveDisconnected()
        return eventId
    }

    private fun steer(correction: Correction) {
        if (interrupted || isStopped) return
        commands.discardDrag()
        commands.releaseModifiers()
        pending +=
            send("input.text.append") {
                put("text", correction.text)
                put("source", "typed")
                put("submission_id", UUID.randomUUID().toString())
            }
        sentRevision = correction.revision
        log(LogLevel.INFO, "Sent a message (${correction.text.length} characters)")
        progress(SessionPhase.THINKING, "Sending your message…")
    }

    private suspend fun receive(event: JsonObject): SessionResult? {
        currentCoroutineContext().ensureActive()
        if (interrupted || isStopped) return null
        val eventType = event.str("type")
        if (eventType != "computer.commands") log(LogLevel.DEBUG, "Received ${eventType?.takeIf(CODE::matches) ?: "an unknown event"}")
        when (eventType) {
            "input.accepted" -> {
                if (pending.remove(event.str("client_event_id")) && pending.isEmpty()) {
                    progress(SessionPhase.THINKING, "Message received")
                }
            }

            "computer.safety.started" -> {
                checking = true
                progress(SessionPhase.THINKING, "Checking the action…")
            }

            "computer.safety.finished" -> {
                if (event.str("outcome") == "blocked") {
                    return failure("Freefall stopped. OpenAI blocked an action.")
                }
                checking = false
            }

            "computer.commands" -> {
                return batch(event["updates"] as? JsonArray ?: return failure("Skydive sent an invalid command batch."))
            }

            "annotations.clear" -> {
                session.draw(commands.clearInk().ink)
            }

            "computer.label.updated" -> {
                val text = event.displayText() ?: event.obj("label")?.displayText()
                if (text != null) serviceLabels++
                if (session.overlayProblem == null) session.showLabel(text)
                if (answers == 0 && text != null) {
                    latestReply = text
                    session.showReply(text)
                }
                spoken(text)
            }

            "error" -> {
                val code = event.code("code", "type", "reason")
                val notice = "Skydive reported an error${code?.let { " ($it)" }.orEmpty()}."
                // An unconfirmed message blocks every later command, so the session cannot continue.
                log(LogLevel.WARNING, notice)
                if (pending.isNotEmpty()) return failure(notice)
                progress(SessionPhase.SERVICE_ERROR, notice)
            }

            "session.closed" -> {
                return disconnected(event)
            }
        }
        return null
    }

    private suspend fun batch(updates: JsonArray): SessionResult? {
        val results = mutableListOf<JsonObject>()
        var terminal: SessionResult? = null
        val precedingBatch = lastInputMillis
        val previousEffects = effects
        val fresh = session.frameAfterInput
        var broken = false
        var hangup = false
        for (update in updates) {
            currentCoroutineContext().ensureActive()
            val item = update.jsonObject
            if (item.str("op") != "ready") continue
            val id = item.str("command_id")?.takeIf(String::isNotBlank) ?: return failure("Skydive sent a command without an ID.")
            val previous = acknowledged[id]
            if (previous != null) {
                results += previous
                if (previous.str("status") != "succeeded") broken = true
                continue
            }
            val command = item.obj("command") ?: return failure("Skydive sent a command without a body.")
            val capture = (item["input_video_capture_ntp_ms"] as? JsonPrimitive)?.longOrNull ?: 0
            val visibleSince = session.visibleSinceMillis
            if (lastVisibleSince != visibleSince) {
                commands.discardDrag()
                lastVisibleSince = visibleSince
            }
            if (commands.display != session.display) commands = commands.resized(session.display)
            val stale =
                visibleSince == null ||
                    if (capture > 0) {
                        session.captureMillis(capture) < maxOf(precedingBatch, visibleSince)
                    } else {
                        uptimeMillis() < visibleSince + UNTIMED_COMMAND_MILLIS
                    }
            var refusal: Refusal? = null
            var rejection: String? = null
            var waited = false
            val began = nanoTime()
            var output: String? = null
            var succeeded = false
            val type = command.str("type").orEmpty()
            val needsFrame = type in POINTER_COMMANDS || commands.isLocalGesture(command)
            val ready = !needsFrame || (fresh && previousEffects == effects)
            val drawing = type.isSkydiveDrawing()
            val current =
                when {
                    type == "computer.stop" || type == "computer.hangup" -> true
                    drawing -> visibleSince != null || command.displayText() != null || session.overlayProblem == null
                    else -> !broken && ready && !stale
                }
            if (current && !checking && pending.isEmpty() && sentRevision == revision && !interrupted) {
                try {
                    val action = commands.parse(command)
                    succeeded = true
                    when (action) {
                        is ScreenCommand.Draw -> {
                            deliver(action.ink)
                        }

                        is ScreenCommand.Input -> {
                            commands.pointer?.let { session.moveCursor(it.x, it.y) }
                            repeat(action.count) {
                                if (succeeded) succeeded = perform(action, type, visibleSince)
                            }
                            if (!succeeded) refusal = refusal(stale = true)
                        }

                        is ScreenCommand.Wait -> {
                            waited = true
                            val polling = type == "computer.sleep" && lastPhase.notice != null
                            if (!polling) progress(SessionPhase.ACTING, "Waiting…")
                            val correction = withTimeoutOrNull(action.millis) { corrections.receive() }
                            if (correction != null) {
                                steer(correction)
                                succeeded = false
                                refusal = Refusal.NEW_USER_MESSAGE_PENDING
                            } else if (!polling) {
                                progress(SessionPhase.LISTENING, idle)
                            }
                        }

                        ScreenCommand.Move -> {
                            commands.pointer?.let { session.moveCursor(it.x, it.y) }
                        }

                        ScreenCommand.Inspect -> {
                            output = commands.pointer?.let { "Android (${it.x}, ${it.y})" } ?: "Android"
                        }

                        ScreenCommand.Finished -> {
                            commands.releaseModifiers()
                            commands.discardDrag()
                            progress(SessionPhase.TURN_ENDED, "Skydive ended its turn. You can send a follow-up in this session.")
                        }

                        ScreenCommand.Hangup -> {
                            hangup = true
                            terminal = result(SessionOutcome.COMPLETED, "Skydive ended the session after $inputSummary.")
                        }
                    }
                } catch (error: SkydiveFailure) {
                    succeeded = false
                    rejection = error.message
                    terminal = failure(checkNotNull(error.message))
                } catch (error: IllegalArgumentException) {
                    succeeded = false
                    commands.discardDrag()
                    val kind = type.removePrefix("computer.").takeIf(CODE::matches) ?: "unrecognized"
                    val skipped = "Skipped $kind" + (error as? SkydiveRejected)?.let { ": ${it.reason}" }.orEmpty()
                    if (drawing) skippedDrawings++
                    rejection = (error as? SkydiveRejected)?.reason
                    refusal =
                        when (error) {
                            is SkydivePointerLost -> Refusal.SCREEN_CHANGED_LOOK_AGAIN
                            is SkydiveRejected -> null
                            else -> Refusal.UNSUPPORTED_ACTION
                        }
                    steps += PhoneActionStep(steps.size + 1, kind, skipped, "unsupported")
                    if (++unsupported >= UNSUPPORTED_LIMIT) {
                        terminal = failure("Skydive sent $UNSUPPORTED_LIMIT inputs in a row that this $device cannot perform.")
                    } else if (!drawing || command.displayText() == null) {
                        progress(SessionPhase.LISTENING, skipped)
                    }
                }
                if (succeeded) unsupported = 0
            } else {
                commands.discardDrag()
                if (drawing) skippedDrawings++
                refusal = refusal(stale || !ready)
                if (!broken) refused(type, refusal)
            }
            if (!succeeded) {
                broken = true
                val reason = rejection ?: refusal?.message ?: "it could not be performed"
                log(LogLevel.WARNING, "${summary(type, command)} did not run: $reason")
            } else if (!waited) {
                log(LogLevel.DEBUG, "${summary(type, command)} succeeded in ${(nanoTime() - began) / 1_000_000} ms")
            }
            val receipt =
                buildJsonObject {
                    put("command_id", id)
                    put("status", if (succeeded) "succeeded" else "failed")
                    put("timestamp", (nanoTime() - startNanos) / 1000)
                    if (succeeded) {
                        output?.let { put("output", it) }
                    } else {
                        put("code", refusal?.code ?: "execution_failed")
                    }
                }
            acknowledged[id] = receipt
            results += receipt
            if (terminal != null) break
        }
        currentCoroutineContext().ensureActive()
        if (results.isNotEmpty()) {
            try {
                send("computer.command.results") {
                    put("results", JsonArray(results))
                    put("held_modifiers", JsonArray(commands.heldModifiers.map(::JsonPrimitive)))
                }
            } catch (error: SkydiveDisconnected) {
                return terminal ?: throw error
            }
            if (hangup) delay(HANGUP_FLUSH_MILLIS)
        }
        return terminal
    }

    /** Describes a command without revealing what it types or writes. */
    private fun summary(
        type: String,
        command: JsonObject,
    ): String {
        val kind = type.removePrefix("computer.").takeIf(CODE::matches) ?: "An unknown command"
        val length = (command.str("text") ?: command.str("character"))?.length
        val point = commands.pointer?.takeIf { type in POINTER_COMMANDS }
        return kind + length?.let { " ($it characters)" }.orEmpty() + point?.let { " at ${it.x}, ${it.y}" }.orEmpty()
    }

    private fun refusal(stale: Boolean): Refusal =
        when {
            session.pausedByUser -> Refusal.SCREEN_CONTROL_PAUSED
            checking -> Refusal.SAFETY_CHECK_PENDING
            pending.isNotEmpty() || sentRevision != revision -> Refusal.NEW_USER_MESSAGE_PENDING
            stale -> Refusal.SCREEN_CHANGED_LOOK_AGAIN
            else -> Refusal.EARLIER_COMMAND_FAILED
        }

    private fun refused(
        type: String,
        refusal: Refusal,
    ) {
        refusals.merge(refusal.code, 1, Int::plus)
        val kind = type.removePrefix("computer.").takeIf(CODE::matches) ?: "unrecognized"
        val detail = "Skipped $kind: ${refusal.message}"
        if (steps.lastOrNull()?.detail == detail) return
        steps += PhoneActionStep(steps.size + 1, kind, detail, "refused")
        progress(lastPhase, lastMessage)
    }

    private suspend fun deliver(ink: SkydiveInk) {
        val mark = ink as? SkydiveInk.Mark
        mark?.label?.let {
            answers++
            latestReply = it
            session.showReply(it)
            session.showAnswer(it)
            spoken(it)
        }
        if (mark != null) {
            session.overlayProblem?.let {
                if (mark.label != null) return
                throw SkydiveRejected(it)
            }
        }
        session.draw(ink)?.let { throw SkydiveRejected(it) }
        if (mark != null) drawings++
    }

    private suspend fun perform(
        action: ScreenCommand.Input,
        type: String,
        visibleSince: Long?,
    ): Boolean {
        currentCoroutineContext().ensureActive()
        val rev = sentRevision
        progress(SessionPhase.ACTING, action.detail)
        val before = nanoTime()
        var status = "outcome_unknown"
        try {
            fun current() =
                !isStopped && !interrupted && rev == revision && visibleSince != null && session.visibleSinceMillis == visibleSince
            if (!current()) {
                status = "not_dispatched"
                return false
            }
            action.visual?.let { session.showInput(it) }
            currentCoroutineContext().ensureActive()
            withContext(NonCancellable) {
                if (!current()) {
                    status = "not_dispatched"
                    return@withContext
                }
                uncertain = true
                uncertainReason = null
                val sent = session.perform(action.command, ::current)
                uncertain = false
                if (!sent) {
                    status = "not_dispatched"
                    return@withContext
                }
                lastInputMillis = uptimeMillis()
                effects++
                status = "ok"
            }
            return status == "ok"
        } catch (error: SkydiveFailure) {
            uncertain = error.inputUncertain
            uncertainReason = error.message?.takeIf { error.inputUncertain && it.isNotBlank() }
            status = if (error.inputUncertain) "outcome_unknown" else "not_dispatched"
            throw error
        } catch (error: SkydiveRejected) {
            uncertain = false
            status = "not_dispatched"
            // Commands chosen before Skydive could see this refusal must not run, such as Enter after refused text.
            lastInputMillis = uptimeMillis()
            throw error
        } finally {
            steps +=
                PhoneActionStep(
                    number = steps.size + 1,
                    kind = action.kind ?: type.removePrefix("computer."),
                    detail = action.detail,
                    status = status,
                    durationMs = (nanoTime() - before) / 1_000_000,
                    backend = session.backend,
                )
            if (!interrupted && !isStopped) progress(SessionPhase.LISTENING, idle)
        }
    }

    private fun spoken(text: String?) {
        val line = text?.replace(Regex("\\s+"), " ")?.trim()?.takeIf { it.isNotEmpty() } ?: return
        progress(SessionPhase.LISTENING, if (line.length > SPOKEN_LIMIT) line.take(SPOKEN_LIMIT - 1) + "…" else line)
    }

    private companion object {
        /** Skydive omits capture times early in a session. Until this passes, such a command predates the current screen. */
        const val UNTIMED_COMMAND_MILLIS = 500L
        const val UNSUPPORTED_LIMIT = 20
        const val SPOKEN_LIMIT = 160
        const val SHUTDOWN_TIMEOUT_MILLIS = 3_000L
        const val HANGUP_FLUSH_MILLIS = 250L
        val POINTER_COMMANDS = setOf("computer.click", "computer.scroll", "computer.drag", "computer.release")
        val CODE = Regex("[A-Za-z0-9_.:-]{1,64}")
    }
}
