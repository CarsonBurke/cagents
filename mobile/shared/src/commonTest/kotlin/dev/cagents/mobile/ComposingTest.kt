package dev.cagents.mobile

import dev.cagents.mobile.client.busyModes
import dev.cagents.mobile.client.reasoningFor
import dev.cagents.mobile.client.runsCommand
import dev.cagents.mobile.client.sendNowCaption
import dev.cagents.mobile.client.sendLabel
import dev.cagents.mobile.client.sendModeDetail
import dev.cagents.mobile.client.sendModeHint
import dev.cagents.mobile.client.sendQueueNowLabel
import dev.cagents.mobile.client.suggestions
import dev.cagents.mobile.protocol.Catalog
import dev.cagents.mobile.protocol.Controls
import dev.cagents.mobile.protocol.ModelChoice
import dev.cagents.mobile.protocol.SendMode
import dev.cagents.mobile.protocol.SendNow
import dev.cagents.mobile.protocol.Skill
import dev.cagents.mobile.protocol.SlashCommand
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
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
        assertEquals("/compact ", suggestions("/compact", catalog, everything, commands = true).single().insert)
    }

    @Test
    fun aListedCompactIsOfferedOnce() {
        val listed = catalog.copy(commands = catalog.commands + SlashCommand("compact", "The provider's own"))
        assertEquals(listOf("The provider's own"), suggestions("/compact", listed, everything, commands = true).map { it.description })
    }

    @Test
    fun aSkillWithoutItsOwnSpellingIsNamedAsACommand() {
        val bare = Catalog(skills = listOf(Skill("bisect", "Find the commit")))
        assertEquals("/bisect ", suggestions("/bis", bare, everything, commands = true).single().insert)
    }

    @Test
    fun onlySkillsAreOfferedWhileATurnRuns() {
        val offered = suggestions("/", catalog, everything, commands = true, busy = true)
        assertEquals(listOf("release", "review"), offered.map { it.name })
        assertTrue(offered.all { it.skill })
    }

    @Test
    fun aCommandIsToldFromAMessageAsTheComputerDoes() {
        for (command in listOf("/review", " /Review the parser", "/release-notes\nshort", "/compact")) {
            assertTrue(runsCommand(command, catalog, everything, commands = true), command)
        }
        for (message in listOf("review", "//review", "/ review", "/", "/release", "/reviews", "/tmp/build.log", "")) {
            assertFalse(runsCommand(message, catalog, everything, commands = true), message)
        }
        assertFalse(runsCommand("/compact", catalog, Controls(), commands = true))
        assertFalse(runsCommand("/review", catalog, everything, commands = false))
    }

    @Test
    fun aNewModelKeepsTheReasoningItOffers() {
        val opus = ModelChoice("opus", "Opus", listOf("low", "high", "xhigh"))
        assertEquals("xhigh", reasoningFor(opus, "xhigh"))
        assertNull(reasoningFor(opus, "max"), "a level the model lacks leaves the provider's default")
        assertNull(reasoningFor(ModelChoice("haiku"), "high"))
        assertNull(reasoningFor(opus, null))
    }

    @Test
    fun sendSaysWhatItDoesInTheDesktopsWords() {
        assertEquals("Steer this turn", sendModeHint(SendMode.Steer))
        assertEquals("Queue for the next turn", sendModeHint(SendMode.Queue))
        assertEquals("Steer the active turn", sendLabel(SendMode.Steer))
        assertEquals("Send message", sendLabel(SendMode.Send))
        assertEquals("Sends when this turn ends", sendModeDetail(SendMode.Queue))
    }

    @Test
    fun theQueueSaysWhatSendingItNowDoes() {
        assertEquals("Send now", sendQueueNowLabel(1))
        assertEquals("Send all 3 now", sendQueueNowLabel(3))
        assertNull(sendNowCaption(null))
        assertEquals("Stopped the turn to send the queue", sendNowCaption(SendNow.Stopped))
    }
}
