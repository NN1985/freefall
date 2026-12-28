package io.github.colonelpanic8.freefall.control

import kotlinx.coroutines.runBlocking
import mockwebserver3.MockResponse
import mockwebserver3.MockWebServer
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import java.io.File
import java.net.InetAddress
import java.nio.file.Files
import java.nio.file.Path

/** Looks up real loopback connections in this machine's socket table. */
class PortalClientTest {
    private val server = MockWebServer()
    private val ownUid = Files.getAttribute(Path.of("/proc/self"), "unix:uid") as Int

    @Before
    fun start() = server.start(InetAddress.getByName("127.0.0.1"), 0)

    @After
    fun stop() = server.close()

    @Test
    fun `the token goes to Portal`() {
        server.enqueue(MockResponse(body = "{}"))

        assertNull(runBlocking { client(portalUid = ownUid).problem() })
        assertEquals("Bearer secret", server.takeRequest().headers["Authorization"])
    }

    @Test
    fun `another app on the port receives nothing`() {
        val client = client(portalUid = ownUid + 1)

        assertTrue(runBlocking { client.problem() }.orEmpty().startsWith("Another app is using port"))
        assertThrows(PortalIdentityException::class.java) {
            runBlocking { client.command(ScreenPrimitives.tap(ScreenPoint(1, 2))) }
        }
        assertThrows(PortalIdentityException::class.java) { runBlocking { client.screenshot() } }
        assertEquals(0, server.requestCount)
    }

    @Test
    fun `nothing is sent when the listener cannot be identified`() {
        assertEquals(PortalIdentity.NOT_INSTALLED, runBlocking { client(portalUid = null).problem() })
        assertEquals(PortalIdentity.SHIZUKU_REQUIRED, runBlocking { client(ownUid) { null }.problem() })
        assertEquals(PortalIdentity.UNCONFIRMED, runBlocking { client(ownUid) { "" }.problem() })
        assertEquals(0, server.requestCount)
    }

    @Test
    fun `only the accepted server end of the connection names an owner`() {
        val client = row("0100007F:C350", "0100007F:1F90", uid = 10_001)
        val otherConnection = row("0100007F:1F90", "0100007F:C351", uid = 10_002)
        val otherAddress = row("0A00000A:1F90", "0100007F:C350", uid = 10_003)
        val unaccepted = row("0100007F:1F90", "0100007F:C350", uid = 0, inode = 0)
        assertNull(peer(client, otherConnection, otherAddress, unaccepted))

        val mapped = "0000000000000000FFFF00000100007F"
        val accepted = row("$mapped:1F90", "$mapped:C350", uid = 10_004)
        assertEquals(10_004, peer(client, otherConnection, otherAddress, accepted))
    }

    private fun client(
        portalUid: Int?,
        table: () -> String? = { File("/proc/net/tcp").readText() + File("/proc/net/tcp6").takeIf(File::exists)?.readText().orEmpty() },
    ) = PortalClient(server.port, { "secret" }, PortalIdentity({ portalUid }, table))

    private fun peer(vararg rows: String) = PortalIdentity.peerUid(rows.joinToString("\n"), clientPort = 50_000, serverPort = 8080)

    private fun row(
        local: String,
        remote: String,
        uid: Int,
        inode: Int = 4242,
    ) = "   1: $local $remote 01 00000000:00000000 00:00000000 00000000 $uid        0 $inode 1 0000000000000000 20 4 30 10 -1"
}
