package io.github.colonelpanic8.freefall.skydive

import io.github.colonelpanic8.freefall.control.CaptureRejected
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.withContext

/**
 * Opens the first working route in the configured order. A [detached] session only considers detached routes,
 * because falling back to the phone's own screen would share something the user did not ask to share.
 */
internal suspend fun openFirstRoute(
    routes: List<ScreenRoute>,
    detached: Boolean,
    beforeMainScreen: suspend () -> Unit,
    measure: suspend (ScreenRoute) -> SkydiveDisplay = { route -> route.capture().use { it.display } },
): Pair<ScreenRoute, SkydiveDisplay> {
    val problems = mutableListOf<String>()
    for (candidate in routes.filter { it.detached == detached }) {
        val problem = candidate.problem()
        if (problem != null) {
            problems += "${candidate.name}: $problem"
            continue
        }
        if (!detached) beforeMainScreen()
        var opened = false
        try {
            candidate.prepare()
            val display = measure(candidate)
            currentCoroutineContext().ensureActive()
            candidate.report(null)
            opened = true
            return candidate to display
        } catch (error: CancellationException) {
            throw error
        } catch (error: CaptureRejected) {
            if (error.secure) throw SkydiveFailure("The current app protects its screen from capture.")
            problems += "${candidate.name} refused screen capture."
        } catch (error: Exception) {
            val detail = error.message?.takeIf { it.isNotBlank() } ?: "Screen capture failed."
            candidate.report(detail)
            problems += "${candidate.name}: $detail"
        } finally {
            if (!opened) withContext(NonCancellable) { runCatching { candidate.release() } }
        }
    }
    throw SkydiveFailure("Freefall could not read the screen. ${problems.joinToString(" ")}")
}
