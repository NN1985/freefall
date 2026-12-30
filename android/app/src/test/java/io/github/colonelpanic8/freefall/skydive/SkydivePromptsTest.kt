package io.github.colonelpanic8.freefall.skydive

import io.github.colonelpanic8.freefall.auth.SubscriptionAccess
import io.github.colonelpanic8.freefall.auth.str
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.jsonObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Test

class SkydivePromptsTest {
    private data class Mode(
        val name: String,
        val replies: SkydiveSignaling.Replies,
        val pinch: Boolean,
        val virtualDisplay: Boolean = false,
        val tts: Boolean = false,
        val notifications: String? = null,
    )

    private val modes =
        listOf(
            Mode("screen share over Shizuku", SkydiveSignaling.Replies.OVERLAY, pinch = true),
            Mode("screen share over Portal", SkydiveSignaling.Replies.IN_APP, pinch = false),
            Mode("virtual display", SkydiveSignaling.Replies.IN_APP, pinch = true, virtualDisplay = true),
            Mode(
                "voice assistant",
                SkydiveSignaling.Replies.IN_APP,
                pinch = true,
                virtualDisplay = true,
                tts = true,
                notifications = "Recent notifications: none",
            ),
            Mode("watch", SkydiveSignaling.Replies.WATCH, pinch = true, virtualDisplay = true),
        )

    private fun Mode.context(customInstructions: String): String {
        val payload =
            SkydiveSignaling(
                access = SubscriptionAccess { error("No network") },
                effort = "low",
                replies = replies,
                virtualDisplay = virtualDisplay,
                ttsReplies = tts,
                notificationsSummary = { notifications },
                customInstructions = customInstructions,
            ).payload("offer", "", SkydiveDisplay(640, 1152, 1080, 1920), pinch)
        return Json
            .parseToJsonElement(payload.toString())
            .jsonObject
            .getValue("session")
            .jsonObject
            .str("context")
            .orEmpty()
    }

    @Test
    fun `blank custom instructions add nothing in any session mode`() {
        for (mode in modes) {
            val plain = mode.context("")
            assertFalse(mode.name, plain.contains(SkydivePrompts.LIVE_CUSTOM_INSTRUCTIONS))
            assertEquals(mode.name, plain, mode.context(" \n\t "))
        }
    }

    @Test
    fun `custom instructions end the context verbatim in every session mode`() {
        val instructions =
            """
            Reply in "Español".

            To log water:
              1. Open Health → {width}
              2. Use computer.text only for typing into an app.
            """.trimIndent()
        for (mode in modes) {
            assertEquals(
                mode.name,
                "${mode.context("")}\n\n${SkydivePrompts.LIVE_CUSTOM_INSTRUCTIONS}\n$instructions",
                mode.context("\n  $instructions \n"),
            )
        }
    }
}
