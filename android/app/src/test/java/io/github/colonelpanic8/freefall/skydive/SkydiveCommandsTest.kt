package io.github.colonelpanic8.freefall.skydive

import io.github.colonelpanic8.freefall.control.ScreenPoint
import io.github.colonelpanic8.freefall.control.ScreenPrimitives
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.int
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import kotlin.math.hypot

class SkydiveCommandsTest {
    private val commands = SkydiveCommands(SkydiveDisplay(640, 1152, 1080, 1920))

    private fun parse(body: String) = commands.parse(Json.parseToJsonElement(body).jsonObject)

    private fun input(body: String) = (parse(body) as ScreenCommand.Input).command

    @Test
    fun `drag and long press scale image pixels to the phone screen`() {
        parse("""{"type":"computer.move","x":{"absolute":160},"y":{"absolute":576}}""")
        assertEquals(
            ScreenPrimitives.swipe(ScreenPoint(270, 960), ScreenPoint(270, 960), ScreenPrimitives.LONG_PRESS_MS),
            input("""{"type":"computer.click","button":"right"}"""),
        )
        assertEquals(
            ScreenPrimitives.swipe(ScreenPoint(270, 960), ScreenPoint(810, 480), 350),
            input("""{"type":"computer.drag","to":{"x":{"relative":320},"y":{"absolute":288}}}"""),
        )
        assertEquals(ScreenPrimitives.tap(ScreenPoint(810, 480)), input("""{"type":"computer.click"}"""))
    }

    @Test
    fun `a drag sent as mouse down and move becomes one Android swipe on release`() {
        parse("""{"type":"computer.move","x":320,"y":990}""")
        assertEquals(ScreenCommand.Move, parse("""{"type":"computer.drag"}"""))
        assertEquals(ScreenCommand.Move, parse("""{"type":"computer.move","y":210}"""))
        assertEquals(
            ScreenPrimitives.swipe(ScreenPoint(540, 1650), ScreenPoint(540, 350), 350),
            input("""{"type":"computer.release","button":"left"}"""),
        )
        parse("""{"type":"computer.move","y":990}""")
        assertEquals(ScreenCommand.Move, parse("""{"type":"computer.hold","button":"left"}"""))
        parse("""{"type":"computer.move","y":210}""")
        assertEquals(
            ScreenPrimitives.swipe(ScreenPoint(540, 1650), ScreenPoint(540, 350), 350),
            input("""{"type":"computer.release","button":"left"}"""),
        )
        parse("""{"type":"computer.drag"}""")
        commands.discardDrag()
        assertEquals(ScreenCommand.Move, parse("""{"type":"computer.release"}"""))
    }

    @Test
    fun `a TV gets wheel ticks and remote buttons instead of touch gestures`() {
        val tv = SkydiveCommands(SkydiveDisplay(960, 544, 1920, 1080), television = true)

        fun input(body: String) = (tv.parse(Json.parseToJsonElement(body).jsonObject) as ScreenCommand.Input).command

        tv.parse(Json.parseToJsonElement("""{"type":"computer.move","x":480,"y":272}""").jsonObject)
        assertEquals(ScreenPrimitives.scroll(ScreenPoint(960, 540), 0, -3), input("""{"type":"computer.scroll","dy":-120}"""))
        assertEquals(ScreenPrimitives.global(ScreenPrimitives.GLOBAL_BACK), input("""{"type":"computer.click","button":"right"}"""))
        assertEquals(ScreenPrimitives.remote("VOLUMEDOWN"), input("""{"type":"computer.press","key":"volume_down"}"""))
        assertEquals(ScreenPrimitives.key(20), input("""{"type":"computer.press","key":"down"}"""))
    }

    @Test
    fun `a negative wheel delta moves down the page with an upward swipe`() {
        parse("""{"type":"computer.move","x":320,"y":1100}""")
        assertEquals(
            ScreenPrimitives.swipe(ScreenPoint(540, 1728), ScreenPoint(540, 1248), 300),
            input("""{"type":"computer.scroll","dy":-288,"dx":0}"""),
        )
        assertEquals(
            ScreenPrimitives.swipe(ScreenPoint(540, 1248), ScreenPoint(540, 1728), 300),
            input("""{"type":"computer.scroll","dy":288,"dx":0}"""),
        )
        assertEquals(ScreenPrimitives.global(ScreenPrimitives.GLOBAL_BACK), input("""{"type":"computer.press","key":"escape"}"""))
        assertEquals(ScreenPrimitives.global(ScreenPrimitives.GLOBAL_HOME), input("""{"type":"computer.hotkey","name":"show_desktop"}"""))
        assertEquals(ScreenPrimitives.inputCommand(" + %", false), input("""{"type":"computer.text","text":" + %"}"""))
    }

    @Test
    fun `a held modifier never turns a chord into a bare key`() {
        assertEquals(ScreenCommand.Move, parse("""{"type":"computer.hold","key":"cmd"}"""))
        assertEquals(listOf("cmd"), commands.heldModifiers)
        for (chord in listOf(
            """{"type":"computer.press","key":"a"}""",
            """{"type":"computer.text","text":"a"}""",
            """{"type":"computer.click","x":100,"y":100}""",
        )) {
            assertTrue(chord, runCatching { parse(chord) }.exceptionOrNull() is IllegalArgumentException)
        }
        assertEquals(ScreenCommand.Move, parse("""{"type":"computer.release","key":"cmd"}"""))
        assertEquals(ScreenPrimitives.inputCommand("a", false), input("""{"type":"computer.press","key":"a"}"""))
        assertTrue(runCatching { parse("""{"type":"computer.hotkey","keys":["cmd","a"]}""") }.isFailure)
        assertEquals(ScreenCommand.Move, parse("""{"type":"computer.release"}"""))
    }

    @Test
    fun `ink accepts mixed point encodings and anchors relative coordinates`() {
        val stroke =
            parse("""{"type":"computer.ink","tool":"pen2","points":["120,240",["+40","+80"],{"x":{"relative":20},"y":320}]}""")
                as ScreenCommand.Draw
        val mark = stroke.ink as SkydiveInk.Mark
        assertEquals(listOf(InkPoint(120f, 240f), InkPoint(160f, 320f), InkPoint(180f, 320f)), mark.points)
        assertEquals(SkydiveInk.Clear, (parse("""{"type":"annotations.clear"}""") as ScreenCommand.Draw).ink)
        val refused = runCatching { parse("""{"type":"computer.ink","tool":"pen2","points":["+40,+80"]}""") }.exceptionOrNull()
        assertEquals("a relative point with nothing drawn before it", (refused as SkydiveRejected).reason)
    }

    @Test
    fun `a reply is drawn from any anchor the service gives it`() {
        fun mark(body: String) = (parse(body) as ScreenCommand.Draw).ink as SkydiveInk.Mark
        mark("""{"type":"computer.ink","tool":"pen","points":["100,200","300,200"]}""")
        assertEquals(
            listOf(InkPoint(300f, 240f)),
            mark("""{"type":"computer.ink","tool":"text1","text":"Here","points":["+0,+40"]}""").points,
        )
        assertEquals(
            SkydiveInk.Mark(listOf(InkPoint(40f, 90f)), 26f, "primary", "Tap the gear"),
            mark("""{"type":"computer.ink","tool":"text1","text":"Tap the gear","points":[40,90]}"""),
        )
        assertEquals(listOf(InkPoint(12f, 34f)), mark("""{"type":"computer.ink","tool":"text","text":"Hi","x":12,"y":34}""").points)
        assertEquals("Here", mark("""{"type":"computer.ink","text":"Here","size":"medium","points":["30,90"]}""").label)
        assertEquals("Wi-Fi", mark("""{"type":"computer.ink","tool":"callout","label":"Wi-Fi","at":{"x":5,"y":6}}""").label)
        val stroke = mark("""{"type":"computer.ink","tool":"highlighter","size":90000,"points":[[-900,5000],[20,30]]}""")
        assertEquals(null, stroke.label)
        assertEquals(2304f, stroke.size)
        for ((body, reason) in listOf(
            """{"type":"computer.ink","tool":"text1","points":["1,2"]}""" to "a label without text",
            """{"type":"computer.ink","tool":"pen"}""" to "ink without points",
            """{"type":"computer.ink","tool":"pen","points":["1;2"]}""" to "a point that is not an x,y pair",
        )) {
            assertEquals(reason, (runCatching { parse(body) }.exceptionOrNull() as SkydiveRejected).reason)
        }
    }

    @Test
    fun `unplaced replies stay on screen and annotation text never becomes typing`() {
        for (body in listOf(
            """{"type":"computer.ink","tool":"text1","text":"Here","points":[]}""",
            """{"type":"computer.ink","tool":"text1","text":"Here","points":["+30,+20"]}""",
            """{"type":"computer.label","title":"Here"}""",
            """{"type":"drawing.text","text":"Here","at":"invalid"}""",
            """{"type":"annotations.text","label_text":"Here","anchor":["20","30"]}""",
        )) {
            val decoder = SkydiveCommands(SkydiveDisplay(640, 1152, 1080, 1920))
            val reply = (decoder.parse(Json.parseToJsonElement(body).jsonObject) as ScreenCommand.Draw).ink as SkydiveInk.Mark
            assertEquals("Here", reply.label)
            val point = reply.points.single()
            assertTrue(point.x in 0f..640f && point.y in 0f..1152f)
        }
        assertEquals(ScreenPrimitives.inputCommand("Here", false), input("""{"type":"computer.text","text":"Here"}"""))
    }

    @Test
    fun `only hangup ends the session and malformed or off screen input is refused`() {
        assertEquals(ScreenCommand.Finished, parse("""{"type":"computer.stop"}"""))
        assertEquals(ScreenCommand.Hangup, parse("""{"type":"computer.hangup"}"""))
        for (json in listOf(
            """{"type":"computer.click","x":320,"y":1152}""",
            """{"type":"computer.click","x":641,"y":42}""",
            """{"type":"computer.click","x":2}""",
            """{"type":"computer.click","button":false}""",
            """{"type":"computer.press","key":"a","modifiers":["ctrl"]}""",
            """{"type":"computer.move","x":{"relative":15,"absolute":33}}""",
        )) {
            assertTrue(json, runCatching { parse(json) }.isFailure)
        }
    }

    @Test
    fun `local @ff zoom commands become symmetric pinch gestures inside safe bounds`() {
        val pinchCommands = SkydiveCommands(SkydiveDisplay(640, 1152, 1080, 1920), supportsPinch = true)

        fun parsePinch(body: String) = pinchCommands.parse(Json.parseToJsonElement(body).jsonObject) as ScreenCommand.Input

        val zoomIn = parsePinch("""{"type":"computer.text","text":"@ff zoom in"}""")
        assertEquals("pinch", zoomIn.command.method)
        assertEquals("pinch", zoomIn.kind)
        val inVisual = zoomIn.visual as InputVisual.Pinch
        assertTrue(inVisual.zoomIn)
        val inStartSpan = hypot((inVisual.startB.x - inVisual.startA.x).toDouble(), (inVisual.startB.y - inVisual.startA.y).toDouble())
        val inEndSpan = hypot((inVisual.endB.x - inVisual.endA.x).toDouble(), (inVisual.endB.y - inVisual.endA.y).toDouble())
        assertTrue("zoom in should spread fingers apart", inEndSpan > inStartSpan * 3.0)
        assertEquals(540, (inVisual.startA.x + inVisual.startB.x) / 2)
        assertEquals(960, (inVisual.startA.y + inVisual.startB.y) / 2)

        val zoomOut = parsePinch("""{"type":"computer.text","text":"@ff zoom out 160,288 large"}""")
        val outVisual = zoomOut.visual as InputVisual.Pinch
        assertFalse(outVisual.zoomIn)
        assertEquals(160, pinchCommands.pointer?.x)
        assertEquals(288, pinchCommands.pointer?.y)
        val outStartSpan = hypot((outVisual.startB.x - outVisual.startA.x).toDouble(), (outVisual.startB.y - outVisual.startA.y).toDouble())
        val outEndSpan = hypot((outVisual.endB.x - outVisual.endA.x).toDouble(), (outVisual.endB.y - outVisual.endA.y).toDouble())
        assertTrue("zoom out should bring fingers together", outStartSpan > outEndSpan * 4.0)
        assertEquals(
            400,
            zoomOut.command.params
                .getValue("duration")
                .jsonPrimitive.int,
        )
        for (point in listOf(outVisual.startA, outVisual.endA, outVisual.startB, outVisual.endB)) {
            assertTrue("x=${point.x} stays inside safe margin", point.x in 65..1015)
            assertTrue("y=${point.y} stays inside safe margin", point.y in 115..1805)
        }

        val edgeZoom = parsePinch("""{"type":"computer.text","text":"@ff zoom in 40 576 small"}""")
        val edgeVisual = edgeZoom.visual as InputVisual.Pinch
        assertEquals(
            300,
            edgeZoom.command.params
                .getValue("duration")
                .jsonPrimitive.int,
        )
        for (point in listOf(edgeVisual.startA, edgeVisual.endA, edgeVisual.startB, edgeVisual.endB)) {
            assertTrue("x=${point.x} stays inside safe margin", point.x in 65..1015)
            assertTrue("y=${point.y} stays inside safe margin", point.y in 115..1805)
        }
    }

    @Test
    fun `malformed @ff requests fail locally without typing while normal text still types`() {
        val pinchCommands = SkydiveCommands(SkydiveDisplay(640, 1152, 1080, 1920), supportsPinch = true)
        for (bad in listOf(
            "@ff",
            "@ff unknown",
            "@ff zoom",
            "@ff zoom in 100",
            "@ff zoom in 999,500",
            "@ff zoom in 100,200 extra",
            "@ff zoom in small large",
        )) {
            val json = Json.parseToJsonElement("""{"type":"computer.text","text":"$bad"}""").jsonObject
            assertTrue(bad, pinchCommands.isLocalGesture(json))
            assertTrue(bad, runCatching { pinchCommands.parse(json) }.exceptionOrNull() is SkydiveRejected)
        }
        val handle = Json.parseToJsonElement("""{"type":"computer.text","text":"@ffuser"}""").jsonObject
        assertFalse(pinchCommands.isLocalGesture(handle))
        assertEquals(ScreenPrimitives.inputCommand("@ffuser", false), (pinchCommands.parse(handle) as ScreenCommand.Input).command)

        // When pinch is disabled (e.g. Portal route), @ff is not intercepted.
        val literal = Json.parseToJsonElement("""{"type":"computer.text","text":"@ff zoom in"}""").jsonObject
        assertFalse(commands.isLocalGesture(literal))
        assertEquals(ScreenPrimitives.inputCommand("@ff zoom in", false), (commands.parse(literal) as ScreenCommand.Input).command)
    }

    @Test
    fun `apps shortcut uses the same display-scoped action as Home`() {
        val commands = SkydiveCommands(SkydiveDisplay(576, 1280, 720, 1600), supportsPinch = true)
        val json = Json.parseToJsonElement("""{"type":"computer.text","text":"@ff apps"}""").jsonObject
        assertTrue(commands.isLocalGesture(json))
        assertEquals(ScreenPrimitives.global(ScreenPrimitives.GLOBAL_HOME), (commands.parse(json) as ScreenCommand.Input).command)
    }

    @Test
    fun `local @ff notifications command dispatches global notifications action`() {
        val pinchCommands = SkydiveCommands(SkydiveDisplay(640, 1152, 1080, 1920), supportsPinch = true)
        val json = Json.parseToJsonElement("""{"type":"computer.text","text":"@ff notifications"}""").jsonObject
        assertTrue(pinchCommands.isLocalGesture(json))
        val parsed = pinchCommands.parse(json) as ScreenCommand.Input
        assertEquals(ScreenPrimitives.global(ScreenPrimitives.GLOBAL_NOTIFICATIONS), parsed.command)
        assertEquals("notifications", parsed.kind)
    }

    @Test
    fun `horizontal scroll with pointer coordinates does not treat y as vertical delta`() {
        val swipe = input("""{"type":"computer.scroll","x":200,"y":500,"dx":100}""")
        assertEquals(ScreenPoint(200, 500), commands.pointer)
        val startY =
            swipe.params
                .getValue("startY")
                .jsonPrimitive.int
        val endY =
            swipe.params
                .getValue("endY")
                .jsonPrimitive.int
        assertEquals(startY, endY)
    }

    @Test
    fun `wait duration is clamped and non-modifier holds do not pollute held_modifiers`() {
        val wait = parse("""{"type":"computer.sleep","ms":120000}""") as ScreenCommand.Wait
        assertEquals(2_000L, wait.millis)
        assertEquals(ScreenCommand.Move, parse("""{"type":"computer.hold","key":"w"}"""))
        assertTrue(commands.heldModifiers.isEmpty())
    }
}
