package io.github.colonelpanic8.freefall.skydive.overlay

import io.github.colonelpanic8.freefall.data.OverlayRestMode
import org.junit.Assert.assertEquals
import org.junit.Test

class HudModeTest {
    @Test
    fun `minimal stays small through actions and replies but surfaces a stream warning until recovery`() {
        val style = OverlayRestMode.MINIMAL
        val start = HudMode.PILL.forStatus(style, HudTone.LISTENING, warning = false)
        assertEquals(HudMode.BEAD, start)
        assertEquals(HudMode.BEAD, start.forStatus(style, HudTone.ACTING, warning = false))
        assertEquals(HudMode.BEAD, HudMode.PEEK.forStatus(style, HudTone.LISTENING, warning = false))
        val warning = start.forStatus(style, HudTone.MUTED_OR_WARN, warning = true)
        assertEquals(HudMode.PILL, warning)
        assertEquals(HudMode.BEAD, warning.forStatus(style, HudTone.MUTED_OR_WARN, warning = false))
    }

    @Test
    fun `a turn notice reveals a resting bead unless the user chose minimal`() {
        val bead = HudMode.BEAD
        assertEquals(HudMode.PILL, bead.forStatus(OverlayRestMode.BEAD, HudTone.LISTENING, warning = false, reveal = true))
        assertEquals(bead, bead.forStatus(OverlayRestMode.MINIMAL, HudTone.LISTENING, warning = false, reveal = true))
    }

    @Test
    fun `updates leave an open card alone and ordinary beads still expand on input`() {
        assertEquals(HudMode.CARD, HudMode.CARD.forStatus(OverlayRestMode.MINIMAL, HudTone.ACTING, warning = false))
        assertEquals(HudMode.PILL, HudMode.BEAD.forStatus(OverlayRestMode.BEAD, HudTone.ACTING, warning = false))
        assertEquals(HudMode.PEEK, HudMode.PEEK.forStatus(OverlayRestMode.PILL, HudTone.LISTENING, warning = false))
    }
}
