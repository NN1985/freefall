package io.github.colonelpanic8.freefall.data

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class LogBufferTest {
    @Test
    fun `the buffer keeps the newest entries with unique ids`() {
        val buffer = LogBuffer(limit = 3, now = { 0L })
        repeat(5) { buffer.add(LogLevel.INFO, "Tag", "event $it") }
        assertEquals(listOf("event 2", "event 3", "event 4"), buffer.entries.value.map { it.message })
        assertEquals(listOf(3L, 4L, 5L), buffer.entries.value.map { it.id })
        buffer.clear()
        assertTrue(buffer.entries.value.isEmpty())
    }

    @Test
    fun `a shared log over the limit keeps its newest lines`() {
        val entries = List(50) { LogEntry(it.toLong(), 0L, LogLevel.WARNING, "FreefallPeer", "event $it") }
        val lines = formatLog(entries, "header", limit = 100).lines()
        assertEquals("header", lines.first())
        assertTrue(lines.size in 2..4)
        assertTrue(lines.last().endsWith("W Peer: event 49"))
    }
}
