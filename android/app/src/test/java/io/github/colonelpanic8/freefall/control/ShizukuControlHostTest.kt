@file:OptIn(kotlinx.coroutines.ExperimentalCoroutinesApi::class)

package io.github.colonelpanic8.freefall.control

import android.content.ServiceConnection
import android.graphics.Bitmap
import android.os.DeadObjectException
import android.os.IBinder
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.asCoroutineDispatcher
import kotlinx.coroutines.async
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.advanceTimeBy
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import kotlinx.serialization.SerializationException
import kotlinx.serialization.json.boolean
import kotlinx.serialization.json.jsonPrimitive
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicLong

class ShizukuControlHostTest {
    @Test
    fun `running binder works even when default Shizuku package is absent`() =
        runTest {
            val dispatcher = StandardTestDispatcher(testScheduler)
            val bridge =
                FakeShizukuBridge(
                    installed = false,
                    binderAlive = true,
                    granted = true,
                )
            val host =
                ShizukuControlHost(
                    bridge = bridge,
                    mainDispatcher = dispatcher,
                    foregroundSurfaceOverride = { true },
                )
            bridge.onBind = { host.onHelperConnected(FakeDeviceControl()) }

            assertEquals(ShizukuControlHost.ALLOWED, host.accessStatus())
            assertEquals(null, host.unavailableReason())
            assertEquals(ShizukuControlHost.ALLOWED, host.requestAccess())
        }

    @Test
    fun `stopped binder distinguishes installed Shizuku from missing Shizuku`() =
        runTest {
            val dispatcher = StandardTestDispatcher(testScheduler)
            val installedBridge = FakeShizukuBridge(installed = true, binderAlive = false, granted = false)
            val installedHost = ShizukuControlHost(bridge = installedBridge, mainDispatcher = dispatcher)
            assertEquals(ShizukuControlHost.SERVER_STOPPED, installedHost.accessStatus())
            assertEquals(ShizukuControlHost.SERVER_STOPPED, installedHost.requestAccess())

            val missingBridge = FakeShizukuBridge(installed = false, binderAlive = false, granted = false)
            val missingHost = ShizukuControlHost(bridge = missingBridge, mainDispatcher = dispatcher)
            assertEquals(ShizukuControlHost.NOT_INSTALLED, missingHost.accessStatus())
            assertEquals(ShizukuControlHost.NOT_INSTALLED, missingHost.requestAccess())
        }

    @Test
    fun `second Allow Shizuku tap replaces stale pending permission request`() =
        runTest {
            val dispatcher = StandardTestDispatcher(testScheduler)
            val bridge = FakeShizukuBridge(installed = true, binderAlive = true, granted = false)
            val host =
                ShizukuControlHost(
                    bridge = bridge,
                    mainDispatcher = dispatcher,
                    foregroundSurfaceOverride = { true },
                )
            bridge.onBind = { host.onHelperConnected(FakeDeviceControl()) }

            val firstAttempt = async(dispatcher) { host.requestAccess() }
            runCurrent()
            assertEquals(1, bridge.permissionRequests)

            // User dismissed the first Shizuku dialog without a callback, then tapped Allow Shizuku again.
            val secondAttempt = async(dispatcher) { host.requestAccess() }
            runCurrent()
            assertEquals(2, bridge.permissionRequests)
            assertTrue(firstAttempt.isCancelled)
            assertTrue(runCatching { firstAttempt.await() }.exceptionOrNull() is CancellationException)

            bridge.granted = true
            bridge.deliverPermissionResult(ShizukuControlHost.PERMISSION_REQUEST_CODE, granted = true)
            assertEquals(ShizukuControlHost.ALLOWED, secondAttempt.await())
        }

    @Test
    fun `binder death fails pending permission instead of hanging`() =
        runTest {
            val dispatcher = StandardTestDispatcher(testScheduler)
            val bridge = FakeShizukuBridge(installed = true, binderAlive = true, granted = false)
            val host =
                ShizukuControlHost(
                    bridge = bridge,
                    mainDispatcher = dispatcher,
                    foregroundSurfaceOverride = { true },
                )

            val attempt = async(dispatcher) { host.requestAccess() }
            runCurrent()
            assertEquals(1, bridge.permissionRequests)

            bridge.binderAlive = false
            bridge.deliverBinderDead()
            assertEquals(ShizukuControlHost.SERVER_STOPPED, attempt.await())
        }

    @Test
    fun `host resume resolves pending permission granted in Shizuku app`() =
        runTest {
            val dispatcher = StandardTestDispatcher(testScheduler)
            val bridge = FakeShizukuBridge(installed = true, binderAlive = true, granted = false)
            val host =
                ShizukuControlHost(
                    bridge = bridge,
                    mainDispatcher = dispatcher,
                    foregroundSurfaceOverride = { true },
                )
            bridge.onBind = { host.onHelperConnected(FakeDeviceControl()) }

            val attempt = async(dispatcher) { host.requestAccess() }
            runCurrent()
            assertEquals(1, bridge.permissionRequests)

            bridge.granted = true
            host.onHostResumed()
            assertEquals(ShizukuControlHost.ALLOWED, attempt.await())
        }

    @Test
    fun `stalled helper binding times out and allows retry`() =
        runTest {
            val dispatcher = StandardTestDispatcher(testScheduler)
            val bridge = FakeShizukuBridge(installed = true, binderAlive = true, granted = true)
            val host =
                ShizukuControlHost(
                    bridge = bridge,
                    mainDispatcher = dispatcher,
                    bindTimeoutMillis = 500L,
                    foregroundSurfaceOverride = { true },
                )

            val firstAttempt = async(dispatcher) { host.requestAccess() }
            advanceTimeBy(600L)
            assertEquals(ShizukuControlHost.HELPER_TIMEOUT, firstAttempt.await())
            assertEquals(1, bridge.unbindCalls)

            bridge.onBind = { host.onHelperConnected(FakeDeviceControl()) }
            assertEquals(ShizukuControlHost.ALLOWED, host.requestAccess())
        }

    @Test
    fun `cancelled bind detaches without making the next attempt wait for the old timeout`() =
        runTest {
            val bridge = FakeShizukuBridge(installed = true, binderAlive = true, granted = true)
            val host =
                ShizukuControlHost(
                    bridge = bridge,
                    mainDispatcher = StandardTestDispatcher(testScheduler),
                    foregroundSurfaceOverride = { true },
                )
            val first = async { host.requestAccess() }
            runCurrent()
            first.cancel()
            runCurrent()
            assertEquals(1, bridge.unbindCalls)
            bridge.onBind = { host.onHelperConnected(FakeDeviceControl()) }
            assertEquals(ShizukuControlHost.ALLOWED, host.requestAccess())
            assertEquals(0L, testScheduler.currentTime)
        }

    @Test
    fun `virtual display lifecycle delegates open, command, and close to Shizuku helper`() =
        runTest {
            val dispatcher = StandardTestDispatcher(testScheduler)
            val bridge = FakeShizukuBridge(installed = true, binderAlive = true, granted = true)
            val fake = FakeDeviceControl()
            val host =
                ShizukuControlHost(
                    bridge = bridge,
                    mainDispatcher = dispatcher,
                    foregroundSurfaceOverride = { true },
                )
            bridge.onBind = { host.onHelperConnected(fake) }

            val display = host.VirtualControl(42L)
            val opening = async { display.open() }
            runCurrent()
            assertEquals(7, display.displayId)
            assertEquals(Triple(720, 1600, 320), fake.openedVirtualDisplay)
            assertEquals(listOf("global"), fake.virtualCommands)
            assertEquals(ScreenPrimitives.global(ScreenPrimitives.GLOBAL_HOME).params.toString(), fake.lastParams)
            display.onAppsReady(0)
            display.onAppsReady(6)
            runCurrent()
            assertTrue(opening.isActive)
            display.onAppsReady(7)
            opening.await()

            display.command(ScreenPrimitives.tap(ScreenPoint(120, 240)))
            assertEquals(listOf("global", "tap"), fake.virtualCommands)

            bridge.deliverBinderDead()
            val late = runCatching { display.command(ScreenPrimitives.tap(ScreenPoint(4, 5))) }
            assertTrue(late.isFailure)
            assertEquals(listOf("global", "tap"), fake.virtualCommands)
            display.close()
            assertEquals(listOf(42L, 42L, 42L, 42L), fake.leases)
            assertEquals(1, fake.closeVirtualDisplayCalls)
        }

    @Test
    fun `a wallpaper-only display never becomes ready and the caller can release it`() =
        runTest {
            val bridge = FakeShizukuBridge(installed = true, binderAlive = true, granted = true)
            val fake = FakeDeviceControl()
            val host = ShizukuControlHost(bridge, mainDispatcher = StandardTestDispatcher(testScheduler))
            bridge.onBind = { host.onHelperConnected(fake) }
            val display = host.VirtualControl(43L)
            val result = runCatching { display.open() }
            assertTrue(result.exceptionOrNull() is ShizukuUnavailableException)
            assertTrue(result.exceptionOrNull()?.message?.contains("Apps screen") == true)
            display.close()
            assertEquals(1, fake.closeVirtualDisplayCalls)
            assertEquals(null, display.displayId)
        }

    @Test
    fun `sticky binder received during init does not synchronously re-enter lazy caller`() =
        runTest {
            val dispatcher = StandardTestDispatcher(testScheduler)
            val bridge =
                FakeShizukuBridge(
                    installed = true,
                    binderAlive = true,
                    granted = true,
                    stickyBinderReceived = true,
                )
            var refreshes = 0

            lateinit var lazyHolder: Lazy<Pair<ShizukuControlHost, Unit>>
            val lazyHost: ShizukuControlHost by lazy {
                ShizukuControlHost(
                    bridge = bridge,
                    mainDispatcher = dispatcher,
                    onAccessChanged = {
                        lazyHolder.value.second
                        refreshes++
                    },
                )
            }
            lazyHolder =
                lazy {
                    lazyHost to Unit
                }

            assertEquals(ShizukuControlHost.ALLOWED, lazyHolder.value.first.accessStatus())
            assertEquals(0, refreshes)

            bridge.deliverBinderReceived()
            assertEquals(1, refreshes)
        }

    @Test
    fun `setOnAccessChanged receives subsequent binder and permission updates`() =
        runTest {
            val dispatcher = StandardTestDispatcher(testScheduler)
            val bridge =
                FakeShizukuBridge(
                    installed = true,
                    binderAlive = true,
                    granted = false,
                    stickyBinderReceived = true,
                )
            val host = ShizukuControlHost(bridge = bridge, mainDispatcher = dispatcher)
            var updates = 0
            host.setOnAccessChanged { updates++ }

            assertEquals(0, updates)
            bridge.deliverBinderReceived()
            bridge.deliverPermissionResult(ShizukuControlHost.PERMISSION_REQUEST_CODE, granted = true)
            bridge.deliverBinderDead()
            assertEquals(3, updates)
        }

    @Test
    fun `pre-dispatch recoverable command failure restarts helper and succeeds on retry`() =
        runTest {
            val dispatcher = StandardTestDispatcher(testScheduler)
            val bridge = FakeShizukuBridge(installed = true, binderAlive = true, granted = true)
            val firstHelper =
                FakeDeviceControl(
                    commandHandler = { _, _, _ ->
                        """{"ok":false,"detail":"touch was not accepted","dispatched":false,"recoverable":true}"""
                    },
                )
            val secondHelper = FakeDeviceControl()
            val helpers = ArrayDeque(listOf(firstHelper, secondHelper))
            var now = 1_000L
            val host =
                ShizukuControlHost(
                    bridge = bridge,
                    mainDispatcher = dispatcher,
                    clockMillis = { now },
                    foregroundSurfaceOverride = { true },
                )
            bridge.onBind = { host.onHelperConnected(helpers.removeFirst()) }

            host.asTransport().command(ScreenPrimitives.tap(ScreenPoint(100, 200)))

            assertEquals(1, firstHelper.commandCalls)
            assertEquals(1, secondHelper.commandCalls)
            assertEquals(1, bridge.unbindRemoveCalls)
        }

    @Test
    fun `persistent recoverable failure marks repaired and respects auto-restart cooldown`() =
        runTest {
            val dispatcher = StandardTestDispatcher(testScheduler)
            val bridge = FakeShizukuBridge(installed = true, binderAlive = true, granted = true)
            val failing = { _: String?, _: String?, _: Long ->
                """{"ok":false,"detail":"touch was not accepted","dispatched":false,"recoverable":true}"""
            }
            val helpers = ArrayDeque(listOf(FakeDeviceControl(failing), FakeDeviceControl(failing), FakeDeviceControl()))
            var now = 1_000L
            val host =
                ShizukuControlHost(
                    bridge = bridge,
                    mainDispatcher = dispatcher,
                    autoRestartCooldownMillis = 30_000L,
                    clockMillis = { now },
                    foregroundSurfaceOverride = { true },
                )
            bridge.onBind = { host.onHelperConnected(helpers.removeFirst()) }

            val firstFailure =
                runCatching { host.asTransport().command(ScreenPrimitives.tap(ScreenPoint(10, 20))) }.exceptionOrNull()
                    as PortalCommandFailure
            assertTrue(firstFailure.repaired)
            assertFalse(firstFailure.dispatched)
            assertTrue(firstFailure.recoverable)
            assertEquals("touch was not accepted", firstFailure.detail)
            assertEquals(1, bridge.unbindRemoveCalls)

            // Immediate follow-up within cooldown does not thrash-restart the helper.
            now += 5_000L
            val secondFailure =
                runCatching { host.asTransport().command(ScreenPrimitives.tap(ScreenPoint(10, 20))) }.exceptionOrNull()
                    as PortalCommandFailure
            assertFalse(secondFailure.repaired)
            assertEquals(1, bridge.unbindRemoveCalls)

            // Once cooldown expires, auto-restart repairs cleanly.
            now += 30_000L
            host.asTransport().command(ScreenPrimitives.tap(ScreenPoint(10, 20)))
            assertEquals(2, bridge.unbindRemoveCalls)
        }

    @Test
    fun `dispatched or non-recoverable failures do not restart helper or duplicate input`() =
        runTest {
            val dispatcher = StandardTestDispatcher(testScheduler)
            val bridge = FakeShizukuBridge(installed = true, binderAlive = true, granted = true)
            val partialHelper =
                FakeDeviceControl(
                    commandHandler = { _, _, _ ->
                        """{"ok":false,"detail":"the gesture was only partly delivered","dispatched":true,"recoverable":true}"""
                    },
                )
            val host =
                ShizukuControlHost(
                    bridge = bridge,
                    mainDispatcher = dispatcher,
                    foregroundSurfaceOverride = { true },
                )
            bridge.onBind = { host.onHelperConnected(partialHelper) }

            val partial =
                runCatching { host.asTransport().command(ScreenPrimitives.tap(ScreenPoint(10, 20))) }.exceptionOrNull()
                    as PortalCommandFailure
            assertTrue(partial.dispatched)
            assertFalse(partial.repaired)
            assertEquals(1, partialHelper.commandCalls)
            assertEquals(0, bridge.unbindRemoveCalls)

            partialHelper.commandHandler = { _, _, _ ->
                """{"ok":false,"detail":"no text field is focused","dispatched":false,"recoverable":false}"""
            }
            val semantic =
                runCatching { host.asTransport().command(ScreenPrimitives.tap(ScreenPoint(10, 20))) }.exceptionOrNull()
                    as PortalCommandFailure
            assertFalse(semantic.dispatched)
            assertFalse(semantic.recoverable)
            assertFalse(semantic.repaired)
            assertEquals(2, partialHelper.commandCalls)
            assertEquals(0, bridge.unbindRemoveCalls)
        }

    @Test
    fun `mid-command remote exception distinguishes helper crash from stopped Shizuku without retrying`() =
        runTest {
            val dispatcher = StandardTestDispatcher(testScheduler)
            val bridge = FakeShizukuBridge(installed = true, binderAlive = true, granted = true)
            val crashingHelper = FakeDeviceControl(commandHandler = { _, _, _ -> throw DeadObjectException() })
            val host =
                ShizukuControlHost(
                    bridge = bridge,
                    mainDispatcher = dispatcher,
                    foregroundSurfaceOverride = { true },
                )
            bridge.onBind = { host.onHelperConnected(crashingHelper) }

            val helperCrash =
                runCatching { host.asTransport().command(ScreenPrimitives.tap(ScreenPoint(10, 20))) }.exceptionOrNull()
                    as ShizukuUnavailableException
            assertEquals(ShizukuControlHost.HELPER_STOPPED_DURING_INPUT, helperCrash.message)
            assertTrue(helperCrash.inputUncertain)
            assertEquals(1, crashingHelper.commandCalls)

            val serverDeathHelper =
                FakeDeviceControl(
                    commandHandler = { _, _, _ ->
                        bridge.binderAlive = false
                        throw DeadObjectException()
                    },
                )
            bridge.onBind = { host.onHelperConnected(serverDeathHelper) }
            val serverDeath =
                runCatching { host.asTransport().command(ScreenPrimitives.tap(ScreenPoint(10, 20))) }.exceptionOrNull()
                    as ShizukuUnavailableException
            assertEquals(ShizukuControlHost.SERVER_STOPPED, serverDeath.message)
            assertTrue(serverDeath.inputUncertain)
            assertEquals(1, serverDeathHelper.commandCalls)
        }

    @Test
    fun `videoFrame recovers from helper crash when Shizuku server is still running`() =
        runTest {
            val dispatcher = StandardTestDispatcher(testScheduler)
            val bridge = FakeShizukuBridge(installed = true, binderAlive = true, granted = true)
            val deadHelper = FakeDeviceControl(videoFrameHandler = { _, _ -> throw DeadObjectException() })
            val liveHelper =
                FakeDeviceControl(
                    videoFrameHandler = { size, _ ->
                        size?.set(0, 1080)
                        size?.set(1, 2400)
                        null
                    },
                )
            val helpers = ArrayDeque(listOf(deadHelper, liveHelper))
            val host =
                ShizukuControlHost(
                    bridge = bridge,
                    mainDispatcher = dispatcher,
                    foregroundSurfaceOverride = { true },
                )
            bridge.onBind = { host.onHelperConnected(helpers.removeFirst()) }

            // liveHelper returns dimensions cleanly through withFrameRecovery.
            val frame =
                host.withFrameRecovery { helper ->
                    val size = IntArray(2)
                    helper.videoFrame(size, 4_000L)
                    size[0] to size[1]
                }
            assertEquals(1080 to 2400, frame)
            assertEquals(1, deadHelper.videoFrameCalls)
            assertEquals(1, liveHelper.videoFrameCalls)
        }

    @Test
    fun `concurrent frame call recovers cleanly when command restarts the helper`() =
        runBlocking {
            Executors.newSingleThreadExecutor().asCoroutineDispatcher().use { dispatcher ->
                val bridge = FakeShizukuBridge(installed = true, binderAlive = true, granted = true)
                val frameEntered = CountDownLatch(1)
                val killFrame = CountDownLatch(1)
                val firstHelper =
                    FakeDeviceControl(
                        commandHandler = { _, _, _ ->
                            """{"ok":false,"detail":"touch was not accepted","dispatched":false,"recoverable":true}"""
                        },
                        videoFrameHandler = { _, _ ->
                            frameEntered.countDown()
                            assertTrue(killFrame.await(5, TimeUnit.SECONDS))
                            throw DeadObjectException()
                        },
                    )
                val secondHelper =
                    FakeDeviceControl(
                        videoFrameHandler = { size, _ ->
                            size?.set(0, 1080)
                            size?.set(1, 2400)
                            null
                        },
                    )
                val helpers = ArrayDeque(listOf(firstHelper, secondHelper))
                val host =
                    ShizukuControlHost(
                        bridge = bridge,
                        mainDispatcher = dispatcher,
                        ipcDispatcher = Dispatchers.IO.limitedParallelism(4),
                        clockMillis = { 1_000L },
                        foregroundSurfaceOverride = { true },
                    )
                bridge.onBind = { host.onHelperConnected(helpers.removeFirst()) }
                bridge.onUnbind = { remove -> if (remove) killFrame.countDown() }

                // Prime binding so both calls start on firstHelper.
                assertEquals(ShizukuControlHost.ALLOWED, host.requestAccess())

                val frameJob =
                    async(dispatcher) {
                        host.withFrameRecovery { helper ->
                            val size = IntArray(2)
                            helper.videoFrame(size, 4_000L)
                            size[0] to size[1]
                        }
                    }
                assertTrue(frameEntered.await(5, TimeUnit.SECONDS))

                val commandJob = async(dispatcher) { host.asTransport().command(ScreenPrimitives.tap(ScreenPoint(50, 60))) }

                assertTrue(commandJob.await())
                assertEquals(1080 to 2400, frameJob.await())
                assertEquals(1, firstHelper.commandCalls)
                assertEquals(1, secondHelper.commandCalls)
                assertEquals(1, firstHelper.videoFrameCalls)
                assertEquals(1, secondHelper.videoFrameCalls)
                assertEquals(1, bridge.unbindRemoveCalls)
            }
        }

    @Test
    fun `frame capture error does not kill helper while a command is in flight`() =
        runBlocking {
            Executors.newSingleThreadExecutor().asCoroutineDispatcher().use { dispatcher ->
                val bridge = FakeShizukuBridge(installed = true, binderAlive = true, granted = true)
                val commandEntered = CountDownLatch(1)
                val finishCommand = CountDownLatch(1)
                val helper =
                    FakeDeviceControl(
                        commandHandler = { _, _, _ ->
                            commandEntered.countDown()
                            assertTrue(finishCommand.await(5, TimeUnit.SECONDS))
                            """{"ok":true}"""
                        },
                        videoFrameHandler = { _, _ -> throw IllegalStateException("The screen could not be captured") },
                    )
                val host =
                    ShizukuControlHost(
                        bridge = bridge,
                        mainDispatcher = dispatcher,
                        ipcDispatcher = Dispatchers.IO.limitedParallelism(4),
                        foregroundSurfaceOverride = { true },
                    )
                bridge.onBind = { host.onHelperConnected(helper) }

                val commandJob = async(dispatcher) { host.asTransport().command(ScreenPrimitives.tap(ScreenPoint(10, 20))) }
                assertTrue(commandEntered.await(5, TimeUnit.SECONDS))

                val frameResult =
                    runCatching {
                        host.withFrameRecovery { bound ->
                            val size = IntArray(2)
                            bound.videoFrame(size, 4_000L)
                            size[0]
                        }
                    }
                assertTrue(frameResult.exceptionOrNull() is IllegalStateException)
                assertEquals(0, bridge.unbindRemoveCalls)

                finishCommand.countDown()
                assertTrue(commandJob.await())
                assertEquals(1, helper.commandCalls)
            }
        }

    @Test
    fun `frame timeout does not kill helper while a command is in flight`() =
        runBlocking {
            Executors.newSingleThreadExecutor().asCoroutineDispatcher().use { dispatcher ->
                val bridge = FakeShizukuBridge(installed = true, binderAlive = true, granted = true)
                val helperMonitor = Any()
                val commandEntered = CountDownLatch(1)
                val finishCommand = CountDownLatch(1)
                val helper =
                    FakeDeviceControl(
                        commandHandler = { _, _, _ ->
                            synchronized(helperMonitor) {
                                commandEntered.countDown()
                                assertTrue(finishCommand.await(5, TimeUnit.SECONDS))
                                """{"ok":true}"""
                            }
                        },
                        videoFrameHandler = { size, _ ->
                            synchronized(helperMonitor) {
                                size?.set(0, 1080)
                                size?.set(1, 2400)
                                null
                            }
                        },
                    )
                val host =
                    ShizukuControlHost(
                        bridge = bridge,
                        mainDispatcher = dispatcher,
                        ipcDispatcher = Dispatchers.IO.limitedParallelism(4),
                        frameTimeoutMillis = 100L,
                        foregroundSurfaceOverride = { true },
                    )
                bridge.onBind = { host.onHelperConnected(helper) }

                val commandJob = async(dispatcher) { host.asTransport().command(ScreenPrimitives.tap(ScreenPoint(10, 20))) }
                assertTrue(commandEntered.await(5, TimeUnit.SECONDS))

                val frameJob =
                    async(dispatcher) {
                        host.withFrameRecovery { bound ->
                            val size = IntArray(2)
                            bound.videoFrame(size, 100L)
                            size[0] to size[1]
                        }
                    }

                // Let the queued frame call exceed frameTimeoutMillis + 500ms while the command still holds the monitor.
                Thread.sleep(750L)
                assertEquals(0, bridge.unbindRemoveCalls)
                assertTrue(commandJob.isActive)

                finishCommand.countDown()
                assertTrue(commandJob.await())
                assertEquals(1080 to 2400, frameJob.await())
                assertEquals(0, bridge.unbindRemoveCalls)
                assertEquals(1, helper.commandCalls)
            }
        }

    @Test
    fun `hung frame cancellation does not kill helper while a command is in flight`() =
        runBlocking {
            Executors.newSingleThreadExecutor().asCoroutineDispatcher().use { dispatcher ->
                val bridge = FakeShizukuBridge(installed = true, binderAlive = true, granted = true)
                val commandEntered = CountDownLatch(1)
                val finishCommand = CountDownLatch(1)
                val frameEntered = CountDownLatch(1)
                val now = AtomicLong(1_000L)
                val helper =
                    FakeDeviceControl(
                        commandHandler = { _, _, _ ->
                            commandEntered.countDown()
                            assertTrue(finishCommand.await(5, TimeUnit.SECONDS))
                            """{"ok":true}"""
                        },
                        videoFrameHandler = { _, _ ->
                            frameEntered.countDown()
                            assertTrue(finishCommand.await(5, TimeUnit.SECONDS))
                            null
                        },
                    )
                val host =
                    ShizukuControlHost(
                        bridge = bridge,
                        mainDispatcher = dispatcher,
                        ipcDispatcher = Dispatchers.IO.limitedParallelism(4),
                        hungCancelMillis = 2_500L,
                        clockMillis = now::get,
                        foregroundSurfaceOverride = { true },
                    )
                bridge.onBind = { host.onHelperConnected(helper) }

                val commandJob = async(dispatcher) { host.asTransport().command(ScreenPrimitives.tap(ScreenPoint(10, 20))) }
                assertTrue(commandEntered.await(5, TimeUnit.SECONDS))

                val frameJob =
                    async(dispatcher) {
                        host.withFrameRecovery { bound ->
                            bound.videoFrame(IntArray(2), 4_000L)
                            1
                        }
                    }
                assertTrue(frameEntered.await(5, TimeUnit.SECONDS))
                now.addAndGet(3_000L)
                frameJob.cancel()
                frameJob.join()
                assertEquals(0, bridge.unbindRemoveCalls)

                finishCommand.countDown()
                assertTrue(commandJob.await())
                assertEquals(0, bridge.unbindRemoveCalls)
            }
        }

    @Test
    fun `cancellation retires a hung helper without disturbing fast calls`() =
        runBlocking {
            Executors.newSingleThreadExecutor().asCoroutineDispatcher().use { dispatcher ->
                val bridge = FakeShizukuBridge(installed = true, binderAlive = true, granted = true)
                val fastEntered = CountDownLatch(1)
                val releaseFast = CountDownLatch(1)
                val hungEntered = CountDownLatch(1)
                val releaseHung = CountDownLatch(1)
                val now = AtomicLong(1_000L)
                val firstHelper =
                    FakeDeviceControl(
                        videoFrameHandler = { _, _ ->
                            if (fastEntered.count > 0) {
                                fastEntered.countDown()
                                releaseFast.await(5, TimeUnit.SECONDS)
                            } else {
                                hungEntered.countDown()
                                releaseHung.await(5, TimeUnit.SECONDS)
                            }
                            null
                        },
                    )
                val freshHelper = FakeDeviceControl()
                val helpers = ArrayDeque(listOf(firstHelper, freshHelper))
                val host =
                    ShizukuControlHost(
                        bridge = bridge,
                        mainDispatcher = dispatcher,
                        ipcDispatcher = Dispatchers.IO.limitedParallelism(4),
                        hungCancelMillis = 2_500L,
                        clockMillis = now::get,
                        foregroundSurfaceOverride = { true },
                    )
                bridge.onBind = { host.onHelperConnected(helpers.removeFirst()) }

                // Fast cancel (< hungCancelMillis) leaves helper intact.
                val fastJob =
                    async(dispatcher) {
                        host.withFrameRecovery {
                            it.videoFrame(IntArray(2), 4_000L)
                            1
                        }
                    }
                assertTrue(fastEntered.await(5, TimeUnit.SECONDS))
                now.addAndGet(100L)
                fastJob.cancel()
                fastJob.join()
                releaseFast.countDown()
                assertEquals(0, bridge.unbindRemoveCalls)

                // Hung cancel (>= hungCancelMillis) retires and removes the wedged helper.
                val hungJob =
                    async(dispatcher) {
                        host.withFrameRecovery {
                            it.videoFrame(IntArray(2), 4_000L)
                            2
                        }
                    }
                assertTrue(hungEntered.await(5, TimeUnit.SECONDS))
                now.addAndGet(3_000L)
                hungJob.cancel()
                hungJob.join()
                releaseHung.countDown()
                assertEquals(1, bridge.unbindRemoveCalls)

                assertTrue(host.asTransport().command(ScreenPrimitives.tap(ScreenPoint(1, 2))))
                assertEquals(1, freshHelper.commandCalls)
            }
        }

    @Test
    fun `post-restart retry aborts without resending when canRetry turns false`() =
        runTest {
            val dispatcher = StandardTestDispatcher(testScheduler)
            val bridge = FakeShizukuBridge(installed = true, binderAlive = true, granted = true)
            val firstHelper =
                FakeDeviceControl(
                    commandHandler = { _, _, _ ->
                        """{"ok":false,"detail":"touch was not accepted","dispatched":false,"recoverable":true}"""
                    },
                )
            val secondHelper = FakeDeviceControl()
            val helpers = ArrayDeque(listOf(firstHelper, secondHelper))
            var stillActive = true
            val host =
                ShizukuControlHost(
                    bridge = bridge,
                    mainDispatcher = dispatcher,
                    foregroundSurfaceOverride = { true },
                )
            bridge.onBind = { host.onHelperConnected(helpers.removeFirst()) }
            bridge.onUnbind = { remove -> if (remove) stillActive = false }

            val dispatched = host.asTransport().command(ScreenPrimitives.tap(ScreenPoint(10, 20))) { stillActive }
            assertFalse(dispatched)
            assertEquals(1, firstHelper.commandCalls)
            assertEquals(0, secondHelper.commandCalls)
            assertEquals(1, bridge.unbindRemoveCalls)
        }

    @Test
    fun `missing reply safety flags fail closed without retrying`() =
        runTest {
            val dispatcher = StandardTestDispatcher(testScheduler)
            val bridge = FakeShizukuBridge(installed = true, binderAlive = true, granted = true)
            val legacyHelper =
                FakeDeviceControl(
                    commandHandler = { _, _, _ -> """{"ok":false,"detail":"legacy error"}""" },
                )
            val host =
                ShizukuControlHost(
                    bridge = bridge,
                    mainDispatcher = dispatcher,
                    foregroundSurfaceOverride = { true },
                )
            bridge.onBind = { host.onHelperConnected(legacyHelper) }

            val failure =
                runCatching { host.asTransport().command(ScreenPrimitives.tap(ScreenPoint(10, 20))) }.exceptionOrNull()
                    as PortalCommandFailure
            assertTrue(failure.dispatched)
            assertFalse(failure.recoverable)
            assertFalse(failure.repaired)
            assertEquals(1, legacyHelper.commandCalls)
            assertEquals(0, bridge.unbindRemoveCalls)
        }

    @Test
    fun `route tracker does not pin access status and clears stale errors when Shizuku returns`() {
        val tracker = ShizukuRouteTracker()
        tracker.onAccessUpdated(ShizukuControlHost.ALLOWED)
        tracker.report("shizuku", ShizukuControlHost.SERVER_STOPPED)
        assertEquals(
            ScreenRouteStatus.Health.READY,
            tracker.probe(ShizukuControlHost.ALLOWED, virtualDisplay = false).health,
        )

        tracker.report("shizuku", ShizukuControlHost.HELPER_TIMEOUT)
        assertEquals(
            ScreenRouteStatus.Health.ERROR,
            tracker.probe(ShizukuControlHost.ALLOWED, virtualDisplay = false).health,
        )

        assertFalse(tracker.onAccessUpdated(ShizukuControlHost.SERVER_STOPPED))
        assertEquals(
            ScreenRouteStatus.Health.SETUP_NEEDED,
            tracker.probe(ShizukuControlHost.SERVER_STOPPED, virtualDisplay = false).health,
        )

        // When Shizuku restarts and becomes ALLOWED again, the previous helper error is cleared.
        assertTrue(tracker.onAccessUpdated(ShizukuControlHost.ALLOWED))
        assertEquals(
            ScreenRouteStatus.Health.READY,
            tracker.probe(ShizukuControlHost.ALLOWED, virtualDisplay = false).health,
        )
    }

    @Test
    fun `mid-command timeout removes wedged helper and marks input uncertain`() =
        runTest {
            val dispatcher = StandardTestDispatcher(testScheduler)
            val bridge = FakeShizukuBridge(installed = true, binderAlive = true, granted = true)
            val wedgedHelper =
                FakeDeviceControl(
                    commandHandler = { _, _, _ -> throw ShizukuUnavailableException(ShizukuControlHost.HELPER_TIMEOUT) },
                )
            val freshHelper = FakeDeviceControl()
            val helpers = ArrayDeque(listOf(wedgedHelper, freshHelper))
            val host =
                ShizukuControlHost(
                    bridge = bridge,
                    mainDispatcher = dispatcher,
                    foregroundSurfaceOverride = { true },
                )
            bridge.onBind = { host.onHelperConnected(helpers.removeFirst()) }

            val failure =
                runCatching { host.asTransport().command(ScreenPrimitives.tap(ScreenPoint(10, 20))) }.exceptionOrNull()
                    as ShizukuUnavailableException
            assertEquals(ShizukuControlHost.HELPER_TIMEOUT_DURING_INPUT, failure.message)
            assertTrue(failure.inputUncertain)
            assertEquals(1, wedgedHelper.commandCalls)
            assertEquals(1, bridge.unbindRemoveCalls)

            // Subsequent command gets a fresh helper instead of reusing the wedged one.
            host.asTransport().command(ScreenPrimitives.tap(ScreenPoint(10, 20)))
            assertEquals(1, freshHelper.commandCalls)
        }

    @Test
    fun `manual restart fails fast with SERVER_STOPPED when Shizuku is down`() =
        runTest {
            val dispatcher = StandardTestDispatcher(testScheduler)
            val bridge = FakeShizukuBridge(installed = true, binderAlive = false, granted = false)
            val host = ShizukuControlHost(bridge = bridge, mainDispatcher = dispatcher)

            val failure = runCatching { host.restartHelper() }.exceptionOrNull() as ShizukuUnavailableException
            assertEquals(ShizukuControlHost.SERVER_STOPPED, failure.message)
            assertEquals(0, bridge.unbindCalls)
        }

    @Test
    fun `user service retry and failure encoding policies classify dispatched and semantic failures`() {
        val rejectedTap = ShizukuPrimitives.Failure("touch was not accepted", dispatched = false, recoverable = true)
        assertTrue(shouldReleaseAutomation(rejectedTap))
        assertTrue(canRetryCommandAfterReconnect(rejectedTap))
        val encodedTap = encodeCommandFailure(rejectedTap)
        assertEquals("touch was not accepted", encodedTap["detail"]?.jsonPrimitive?.content)
        assertFalse(encodedTap["dispatched"]!!.jsonPrimitive.boolean)
        assertTrue(encodedTap["recoverable"]!!.jsonPrimitive.boolean)

        val partialGesture = ShizukuPrimitives.Failure("the gesture was only partly delivered", dispatched = true, recoverable = true)
        assertTrue(shouldReleaseAutomation(partialGesture))
        assertFalse(canRetryCommandAfterReconnect(partialGesture))
        val encodedPartial = encodeCommandFailure(partialGesture)
        assertTrue(encodedPartial["dispatched"]!!.jsonPrimitive.boolean)
        assertTrue(encodedPartial["recoverable"]!!.jsonPrimitive.boolean)

        val noField = ShizukuPrimitives.Failure("no text field is focused", dispatched = false, recoverable = false)
        assertFalse(shouldReleaseAutomation(noField))
        assertFalse(canRetryCommandAfterReconnect(noField))
        val encodedNoField = encodeCommandFailure(noField)
        assertFalse(encodedNoField["recoverable"]!!.jsonPrimitive.boolean)

        val disconnected = IllegalStateException("UiAutomation not connected")
        assertTrue(shouldReleaseAutomation(disconnected))
        assertTrue(canRetryCommandAfterReconnect(disconnected))
        assertEquals("UiAutomation not connected", encodeCommandFailure(disconnected)["detail"]?.jsonPrimitive?.content)

        val missingKey = NoSuchElementException("Key x is missing in the map.")
        assertFalse(shouldReleaseAutomation(missingKey))
        assertFalse(canRetryCommandAfterReconnect(missingKey))
        assertFalse(encodeCommandFailure(missingKey)["recoverable"]!!.jsonPrimitive.boolean)

        val badJson = SerializationException("Unexpected JSON token")
        assertFalse(shouldReleaseAutomation(badJson))
        assertFalse(canRetryCommandAfterReconnect(badJson))
        assertFalse(canRetryCommandAfterReconnect(IllegalArgumentException("Unsupported command")))
    }

    internal class FakeShizukuBridge(
        var installed: Boolean = true,
        var binderAlive: Boolean = true,
        var granted: Boolean = false,
        var preV11: Boolean = false,
        var stickyBinderReceived: Boolean = false,
    ) : ShizukuBridge {
        var permissionRequests = 0
        var unbindCalls = 0
        var unbindRemoveCalls = 0
        var onBind: (() -> Unit)? = null
        var onUnbind: ((Boolean) -> Unit)? = null

        private var permissionResultCallback: ((Int, Boolean) -> Unit)? = null
        private var binderDeadCallback: (() -> Unit)? = null
        private var binderReceivedCallback: (() -> Unit)? = null

        override fun addListeners(
            onPermissionResult: (requestCode: Int, granted: Boolean) -> Unit,
            onBinderDead: () -> Unit,
            onBinderReceived: () -> Unit,
        ) {
            permissionResultCallback = onPermissionResult
            binderDeadCallback = onBinderDead
            binderReceivedCallback = onBinderReceived
            if (stickyBinderReceived) {
                onBinderReceived()
            }
        }

        override fun isInstalled(): Boolean = installed

        override fun openApp(): Boolean = installed

        override fun isPreV11(): Boolean = preV11

        override fun pingBinder(): Boolean = binderAlive

        override fun permissionGranted(): Boolean = granted

        override fun requestPermission(requestCode: Int) {
            permissionRequests++
        }

        override fun bindUserService(connection: ServiceConnection) {
            onBind?.invoke()
        }

        override fun unbindUserService(
            connection: ServiceConnection,
            remove: Boolean,
        ) {
            unbindCalls++
            if (remove) unbindRemoveCalls++
            onUnbind?.invoke(remove)
        }

        override fun isServiceAlive(service: IDeviceControl): Boolean = true

        fun deliverPermissionResult(
            requestCode: Int,
            granted: Boolean,
        ) {
            permissionResultCallback?.invoke(requestCode, granted)
        }

        fun deliverBinderDead() {
            binderDeadCallback?.invoke()
        }

        fun deliverBinderReceived() {
            binderReceivedCallback?.invoke()
        }
    }

    internal class FakeDeviceControl(
        var commandHandler: (String?, String?, Long) -> String = { _, _, _ -> """{"ok":true}""" },
        var videoFrameHandler: (IntArray?, Long) -> Bitmap? = { _, _ -> null },
    ) : IDeviceControl {
        var openedVirtualDisplay: Triple<Int, Int, Int>? = null
        var closeVirtualDisplayCalls = 0
        var commandCalls = 0
        var videoFrameCalls = 0
        val virtualCommands = mutableListOf<String>()
        var lastParams: String? = null
        val leases = mutableListOf<Long>()

        override fun asBinder(): IBinder? = null

        override fun destroy() = Unit

        override fun command(
            method: String?,
            params: String?,
            timeoutMillis: Long,
        ): String {
            commandCalls++
            return commandHandler(method, params, timeoutMillis)
        }

        override fun videoFrame(
            screenSize: IntArray?,
            timeoutMillis: Long,
        ): Bitmap? {
            videoFrameCalls++
            return videoFrameHandler(screenSize, timeoutMillis)
        }

        override fun openVirtualDisplay(
            leaseId: Long,
            width: Int,
            height: Int,
            densityDpi: Int,
            allowSharedWake: Boolean,
            timeoutMillis: Long,
        ): Int {
            leases += leaseId
            openedVirtualDisplay = Triple(width, height, densityDpi)
            return 7
        }

        override fun closeVirtualDisplay(leaseId: Long) {
            leases += leaseId
            closeVirtualDisplayCalls++
        }

        override fun virtualCommand(
            leaseId: Long,
            method: String?,
            params: String?,
            timeoutMillis: Long,
        ): String {
            leases += leaseId
            if (method != null) virtualCommands += method
            lastParams = params
            return """{"ok":true}"""
        }

        override fun virtualVideoFrame(
            leaseId: Long,
            screenSize: IntArray?,
            metadata: LongArray?,
            timeoutMillis: Long,
        ): Bitmap? = null
    }
}
