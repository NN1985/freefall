@file:OptIn(kotlinx.coroutines.ExperimentalCoroutinesApi::class)

package io.github.colonelpanic8.freefall.control

import io.github.colonelpanic8.freefall.control.ShizukuControlHostTest.FakeDeviceControl
import io.github.colonelpanic8.freefall.control.ShizukuControlHostTest.FakeShizukuBridge
import io.github.colonelpanic8.freefall.skydive.ScreenRoute
import io.github.colonelpanic8.freefall.skydive.SkydiveDisplay
import io.github.colonelpanic8.freefall.skydive.SkydiveFailure
import io.github.colonelpanic8.freefall.skydive.StartupBudget
import io.github.colonelpanic8.freefall.skydive.openFirstRoute
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.Runnable
import kotlinx.coroutines.async
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.advanceTimeBy
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import kotlin.coroutines.CoroutineContext

class ShizukuStartupTest {
    @Test
    fun `a helper that never connects is named before the screen stage expires`() =
        runTest {
            val startup = Startup(this)
            val failure = startup.failure(startup.shizuku)

            assertTrue(failure.message!!.contains("shizuku: ${ShizukuControlHost.HELPER_TIMEOUT}"))
            assertFalse(failure.message!!.contains("Check the connection"))
            assertEquals(6_000L, testScheduler.currentTime)
            assertEquals(1, startup.bridge.unbindCalls)
            assertEquals(listOf<Pair<String, String?>>("shizuku" to ShizukuControlHost.HELPER_TIMEOUT), startup.reports)
        }

    @Test
    fun `a slow Portal still opens after the helper never connects`() =
        runTest {
            val startup = Startup(this)
            val (route, _) = startup.open(startup.shizuku, startup.portal(captureMillis = 3_000L))

            assertEquals("portal", route.name)
            assertEquals(9_000L, testScheduler.currentTime)
            assertEquals(1, startup.bridge.unbindCalls)
            assertEquals(listOf("shizuku" to ShizukuControlHost.HELPER_TIMEOUT, "portal" to null), startup.reports)
        }

    @Test
    fun `Portal first opens without starting the helper`() =
        runTest {
            val startup = Startup(this)
            var binds = 0
            startup.bridge.onBind = { binds++ }
            val (route, _) = startup.open(startup.portal(), startup.shizuku)

            assertEquals("portal", route.name)
            assertEquals(0, binds)
        }

    @Test
    fun `a slow helper that connects in time is used`() =
        runTest {
            val startup = Startup(this)
            startup.connectAfter(5_000L)
            val (route, _) = startup.open(startup.shizuku, startup.portal())

            assertEquals("shizuku", route.name)
            assertEquals(5_000L, testScheduler.currentTime)
            assertEquals(0, startup.bridge.unbindCalls)
        }

    @Test
    fun `a slow access check and bind request leave enough time for Portal`() =
        runTest {
            val startup = Startup(this, ipcDispatcher = SlowDispatcher(this, delayMillis = 2_000L))
            val (route, _) = startup.open(startup.shizuku, startup.portal(captureMillis = 3_000L))

            assertEquals("portal", route.name)
            assertEquals(9_000L, testScheduler.currentTime)
            assertEquals(1, startup.bridge.unbindCalls)
        }

    @Test
    fun `an unresponsive Shizuku server leaves time for Portal`() =
        runTest {
            val startup = Startup(this, ipcDispatcher = StuckDispatcher)
            val (route, _) = startup.open(startup.shizuku, startup.portal())

            assertEquals("portal", route.name)
            assertEquals(6_000L, testScheduler.currentTime)
        }

    @Test
    fun `a virtual session never falls back to the phone's own screen`() =
        runTest {
            val startup = Startup(this)
            val display = startup.host.VirtualControl(1L)
            var released = false
            val virtual =
                ScreenRoute(
                    name = "shizuku-virtual",
                    transport = display,
                    detached = true,
                    prepare = display::open,
                    release = { released = true },
                )
            val failure = startup.failure(virtual, startup.shizuku, startup.portal())

            assertTrue(failure.message!!.contains("shizuku-virtual: ${ShizukuControlHost.HELPER_TIMEOUT}"))
            assertEquals(6_000L, testScheduler.currentTime)
            assertTrue(released)
            assertEquals(emptyList<String>(), startup.measured)
            assertEquals(0, startup.mainScreenChecks)
        }

    @Test
    fun `cancelling a pending helper detaches it and does not try Portal`() =
        runTest {
            val startup = Startup(this)
            val job = launch { startup.open(startup.shizuku, startup.portal()) }
            advanceTimeBy(3_000L)
            job.cancel()
            runCurrent()

            assertTrue(job.isCancelled && job.isCompleted)
            assertEquals(1, startup.bridge.unbindCalls)
            assertEquals(emptyList<String>(), startup.measured)
            assertEquals(emptyList<Pair<String, String?>>(), startup.reports)

            startup.connectAfter(0L)
            assertEquals("shizuku", startup.open(startup.shizuku).first.name)
            assertEquals(3_000L, testScheduler.currentTime)
        }

    @Test
    fun `waiting for permission does not use up the helper's startup limit`() =
        runTest {
            val startup = Startup(this, granted = false)
            startup.connectAfter(1_000L)
            val preparing = async { startup.host.prepareForSession() }
            advanceTimeBy(8_000L)
            assertTrue(preparing.isActive)
            assertEquals(1, startup.bridge.permissionRequests)

            startup.bridge.granted = true
            startup.bridge.deliverPermissionResult(ShizukuControlHost.PERMISSION_REQUEST_CODE, granted = true)
            preparing.await()
            assertEquals(9_000L, testScheduler.currentTime)
        }

    @Test
    fun `a denied permission does not prompt again on the next session`() =
        runTest {
            val startup = Startup(this, granted = false)
            val first = async { startup.failure(startup.shizuku) }
            runCurrent()
            startup.bridge.deliverPermissionResult(ShizukuControlHost.PERMISSION_REQUEST_CODE, granted = false)
            assertTrue(first.await().message!!.contains(ShizukuControlHost.PERMISSION_DENIED))

            assertEquals("portal", startup.open(startup.shizuku, startup.portal()).first.name)
            assertEquals(1, startup.bridge.permissionRequests)
        }

    @Test
    fun `setup outside a session keeps the longer helper timeout`() =
        runTest {
            val startup = Startup(this)
            assertEquals(ShizukuControlHost.HELPER_TIMEOUT, startup.host.requestAccess())
            assertEquals(10_000L, testScheduler.currentTime)
        }

    private class Startup(
        private val scope: TestScope,
        granted: Boolean = true,
        ipcDispatcher: CoroutineDispatcher = StandardTestDispatcher(scope.testScheduler),
    ) {
        val bridge = FakeShizukuBridge(granted = granted)
        val host =
            ShizukuControlHost(
                bridge = bridge,
                mainDispatcher = StandardTestDispatcher(scope.testScheduler),
                ipcDispatcher = ipcDispatcher,
                foregroundSurfaceOverride = { true },
                clockMillis = { scope.testScheduler.currentTime },
            )
        val reports = mutableListOf<Pair<String, String?>>()
        val measured = mutableListOf<String>()
        var mainScreenChecks = 0
        private var portalCaptureMillis = 0L

        val shizuku =
            ScreenRoute(
                name = "shizuku",
                transport = host.asTransport(),
                report = { reports += "shizuku" to it },
                prepare = host::prepareForSession,
            )

        fun portal(captureMillis: Long = 0L): ScreenRoute {
            portalCaptureMillis = captureMillis
            return ScreenRoute(name = "portal", transport = host.asTransport(), report = { reports += "portal" to it })
        }

        fun connectAfter(millis: Long) {
            bridge.onBind = {
                scope.launch {
                    delay(millis)
                    host.onHelperConnected(FakeDeviceControl())
                }
            }
        }

        suspend fun open(vararg routes: ScreenRoute): Pair<ScreenRoute, SkydiveDisplay> {
            val budget = StartupBudget({ scope.testScheduler.currentTime }, { _, _ -> })
            return budget.run("Starting screen control", 10_000L) {
                openFirstRoute(routes.toList(), routes.any { it.detached }, { mainScreenChecks++ }) { route ->
                    measured += route.name
                    if (route.name == "portal") delay(portalCaptureMillis)
                    SkydiveDisplay(720, 1280, 1080, 1920)
                }
            }
        }

        suspend fun failure(vararg routes: ScreenRoute) = runCatching { open(*routes) }.exceptionOrNull() as SkydiveFailure
    }

    private class SlowDispatcher(
        private val scope: TestScope,
        private val delayMillis: Long,
    ) : CoroutineDispatcher() {
        override fun dispatch(
            context: CoroutineContext,
            block: Runnable,
        ) {
            scope.launch {
                delay(delayMillis)
                block.run()
            }
        }
    }

    private object StuckDispatcher : CoroutineDispatcher() {
        override fun dispatch(
            context: CoroutineContext,
            block: Runnable,
        ) = Unit
    }
}
