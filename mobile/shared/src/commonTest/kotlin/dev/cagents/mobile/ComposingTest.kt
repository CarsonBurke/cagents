package dev.cagents.mobile

import dev.cagents.mobile.client.busyModes
import dev.cagents.mobile.client.sendNowCaption
import dev.cagents.mobile.client.sendQueueNowLabel
import dev.cagents.mobile.client.suggestions
import dev.cagents.mobile.protocol.Catalog
import dev.cagents.mobile.protocol.Controls
import dev.cagents.mobile.protocol.SendMode
import dev.cagents.mobile.protocol.SendNow
import dev.cagents.mobile.protocol.Skill
import dev.cagents.mobile.protocol.SlashCommand
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertNull
import kotlin.test.assertTrue

class ComposingTest {
    private val everything = Controls(steer = true, queue = true, removeQueued = true, sendQueuedNow = true, compact = true)
    private val catalog = Catalog(
        commands = listOf(SlashCommand("review", "Review the diff"), SlashCommand("release-notes", "Write notes")),
        skills = listOf(Skill("release", "Cut a release", "\$release"), Skill("review", "Shadowed", "/review")),
    )

    @Test
    fun steeringIsTheDefaultWhereTheProviderSteers() {
        assertEquals(listOf(SendMode.Steer, SendMode.Queue), busyModes(everything))
        assertEquals(listOf(SendMode.Steer, SendMode.Queue), busyModes(null), "an older computer steers and queues")
        assertEquals(listOf(SendMode.Queue), busyModes(Controls(queue = true)), "queue when it can't steer")
        assertEquals(listOf(SendMode.Send), busyModes(Controls()), "the provider's own default when it does neither")
    }

    @Test
    fun suggestionsFollowTheTypedNameAndStopAtItsEnd() {
        val offered = suggestions("/rel", catalog, everything, commands = true)
        assertEquals(listOf("release-notes", "release"), offered.map { it.name })
        assertEquals("\$release ", offered.last().insert)
        assertTrue(offered.last().skill)
        assertEquals(listOf("compact"), suggestions("/comp", catalog, everything, commands = true).map { it.name })
        assertEquals(emptyList(), suggestions("/comp", catalog, Controls(), commands = true))
        assertEquals("release-notes", suggestions("/notes", catalog, everything, commands = true).single().name)
        assertEquals(emptyList(), suggestions("/review ", catalog, everything, commands = true))
        assertEquals(emptyList(), suggestions("review", catalog, everything, commands = true))
        assertEquals(emptyList(), suggestions("/", catalog, everything, commands = false))
        assertEquals(5, suggestions("/", catalog, everything, commands = true).size)
    }

    @Test
    fun theQueueSaysWhatSendingItNowDoes() {
        assertEquals("Send now", sendQueueNowLabel(1))
        assertEquals("Send all 3 now", sendQueueNowLabel(3))
        assertNull(sendNowCaption(null))
        assertEquals("Stopped the turn to send the queue", sendNowCaption(SendNow.Stopped))
    }
}
