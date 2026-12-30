package io.github.colonelpanic8.freefall.watch

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import java.nio.ByteBuffer

class WatchMicrophoneTest {
    private val microphone = WatchMicrophone().apply { open = true }

    private fun audio(
        frames: Int,
        level: Int,
    ) = ByteArray(frames * WatchMicrophone.FRAME_BYTES) { index -> (if (index % 2 == 0) level else level shr 8).toByte() }

    private fun WatchMicrophone.send(
        stream: Int,
        frames: Int,
        level: Int,
    ) = audio(frames, level).let { write(stream, it, it.size) }

    /** The level of the next 10 ms, where 0 is silence. */
    private fun WatchMicrophone.next(): Int {
        val target = ByteBuffer.allocate(WatchMicrophone.FRAME_BYTES)
        read(target, WatchMicrophone.FRAME_BYTES)
        return (target.get(0).toInt() and 255) or (target.get(1).toInt() shl 8)
    }

    @Test
    fun `speech before Skydive listens is kept`() {
        microphone.open = false
        val stream = microphone.connect()
        microphone.send(stream, 300, 4_000)
        repeat(100) { assertEquals(0, microphone.next()) }
        microphone.open = true
        repeat(300) { assertEquals(4_000, microphone.next()) }
        assertEquals(0, microphone.next())
    }

    @Test
    fun `a backlog shrinks during pauses without losing speech or the pause itself`() {
        val stream = microphone.connect()
        microphone.send(stream, 100, 4_000)
        microphone.send(stream, 400, 20)
        microphone.send(stream, 100, 5_000)
        val heard = List(600) { microphone.next() }
        assertEquals(100, heard.count { it == 4_000 })
        assertEquals(100, heard.count { it == 5_000 })
        assertEquals(WatchMicrophone.KEPT_QUIET_FRAMES, heard.count { it == 20 })
    }

    @Test
    fun `pauses shrink over steady background noise`() {
        val stream = microphone.connect()
        microphone.send(stream, 50, 600)
        microphone.send(stream, 200, 6_000)
        microphone.send(stream, 400, 600)
        microphone.send(stream, 100, 6_000)
        val heard = List(750) { microphone.next() }
        assertEquals(300, heard.count { it == 6_000 })
        assertTrue(heard.count { it == 600 } < 150)
    }

    @Test
    fun `a stall waits for a few frames before resuming`() {
        val stream = microphone.connect()
        microphone.send(stream, WatchMicrophone.START_FRAMES - 1, 4_000)
        assertEquals(0, microphone.next())
        microphone.send(stream, 1, 4_000)
        assertEquals(4_000, microphone.next())
    }

    @Test
    fun `the last words play after the watch stops sending`() {
        val stream = microphone.connect()
        microphone.send(stream, 3, 4_000)
        microphone.disconnect(stream)
        assertEquals(listOf(4_000, 4_000, 4_000, 0), List(4) { microphone.next() })
    }

    @Test
    fun `a replaced stream can neither write nor disconnect`() {
        val old = microphone.connect()
        val new = microphone.connect()
        microphone.send(old, 50, 4_000)
        microphone.disconnect(old)
        assertTrue(microphone.connected)
        microphone.send(new, 50, 5_000)
        assertEquals(5_000, microphone.next())
    }
}
