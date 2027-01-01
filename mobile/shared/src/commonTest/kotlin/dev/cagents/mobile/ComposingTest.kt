package dev.cagents.mobile

import dev.cagents.mobile.client.busyModes
import dev.cagents.mobile.client.QueueSummary
import dev.cagents.mobile.client.reasoningFor
import dev.cagents.mobile.client.opens
import dev.cagents.mobile.client.runsCommand
import dev.cagents.mobile.client.sendNowCaption
import dev.cagents.mobile.client.sendLabel
import dev.cagents.mobile.client.sendModeDetail
import dev.cagents.mobile.client.sendModeHint
import dev.cagents.mobile.client.suggestions
import dev.cagents.mobile.protocol.AgentStanding
import dev.cagents.mobile.protocol.Catalog
import dev.cagents.mobile.protocol.Controls
import dev.cagents.mobile.protocol.ConversationState
import dev.cagents.mobile.protocol.ModelChoice
import dev.cagents.mobile.protocol.QueuedMessage
import dev.cagents.mobile.protocol.QueueTiming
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
        assertEquals(
            listOf("/review", "/release-notes", "/compact", "\$release"),
            suggestions("/", catalog, everything, commands = true).map { it.label },
            "a skill whose name runs a command isn't offered beside it",
        )
        assertEquals("/compact ", suggestions("/compact", catalog, everything, commands = true).single().insert)
    }

    @Test
    fun suggestionsComeInTheDesktopsOrder() {
        val catalog = Catalog(
            commands = listOf("code-review", "reviewer", "Review", "goal").map { SlashCommand(it) },
            skills = listOf(Skill("review", invocation = "/skill:review"), Skill("reviews", invocation = "/reviews"), Skill("skills", invocation = "/skills")),
        )
        fun offered(draft: String) = suggestions(draft, catalog, controls = null, commands = true).map { it.label }
        // The name itself, then what it opens, then what contains it, each in the provider's order.
        assertEquals(listOf("/Review", "/skill:review", "/reviewer", "/reviews", "/code-review"), offered("/review"))
        // The provider's own spelling finds a skill too.
        assertEquals(listOf("/skill:review"), offered("/skill:re"))
        val many = Catalog(commands = List(40) { SlashCommand("command-$it") })
        assertEquals(40, suggestions("/", many, controls = null, commands = true).size)
    }

    @Test
    fun aLinkedSkillIsNamedByItsPathOnlyWhereAnotherHasItsName() {
        val catalog = Catalog(
            skills = listOf(
                Skill("notes", invocation = "[\$notes](/a/notes)"),
                Skill("lint", invocation = "[\$lint](/a/lint)"),
                Skill("lint", invocation = "[\$lint](/b/lint)"),
            ),
        )
        val offered = suggestions("/", catalog, controls = null, commands = true)
        assertEquals(listOf("\$notes", "\$lint", "\$lint"), offered.map { it.label })
        assertEquals(listOf("\$notes ", "[\$lint](/a/lint) ", "[\$lint](/b/lint) "), offered.map { it.insert })
    }

    @Test
    fun aMessageOpensWithWhatItWasGiven() {
        val offered = suggestions("/", catalog, everything, commands = true)
        fun opening(draft: String) = offered.filter { it.opens(draft) }.map { it.label }
        for (draft in listOf("/review", "/review ", "/Review the parser", "/review\nshort")) {
            assertEquals(listOf("/review"), opening(draft), draft)
        }
        assertEquals(listOf("\$release"), opening("\$release now"))
        for (draft in listOf("", "/", "/rev", "/reviews", "Run /review", "\$Release", "\$release-notes")) {
            assertEquals(emptyList(), opening(draft), draft)
        }
        val linked = suggestions("/", Catalog(skills = listOf("a", "b").map { Skill("lint", invocation = "[\$lint](/$it/lint)") }), null, commands = true)
        assertEquals(listOf(linked[1]), linked.filter { it.opens("[\$lint](/b/lint) the parser") })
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
        assertEquals("Send while it works", sendModeHint(SendMode.Steer))
        assertEquals("Send when it's done", sendModeHint(SendMode.Queue))
        assertEquals("Send while it works", sendLabel(SendMode.Steer))
        assertEquals("Send message", sendLabel(SendMode.Send))
        assertEquals("Waits for this turn to end", sendModeDetail(SendMode.Queue))
    }

    private fun summary(queued: List<QueuedMessage>, busy: Boolean, sendNow: SendNow? = null) =
        QueueSummary(ConversationState(queued = queued, busy = busy, sendNow = sendNow))

    private val steer = QueuedMessage("steer", timing = QueueTiming.NextStep)
    private val followUp = QueuedMessage("later")
    private val handedOff = QueuedMessage("received", withAgent = true)

    @Test
    fun sendingNowCountsOnlyMessagesStillOnTheComputer() {
        fun label(vararg messages: QueuedMessage) = summary(messages.toList(), busy = true).sendNowLabel
        assertEquals("Send now", label(steer))
        assertEquals("Send all 3 now", label(steer, followUp, followUp))
        assertEquals("Send 1 now", label(steer, handedOff))
        assertEquals("Send 2 now", label(steer, followUp, handedOff))
        assertNull(label(handedOff))
        assertNull(sendNowCaption(null))
        assertEquals("Stopped the turn to send the queue", sendNowCaption(SendNow.Stopped))
    }

    @Test
    fun aSteerAndAMessageAlreadyWithTheAgentGoAtTheSameTime() {
        for (message in listOf(steer, handedOff)) {
            val queue = summary(listOf(message), busy = true)
            assertEquals("Queued for the agent's next step", queue.title)
            assertNull(queue.timing(message))
        }
        assertEquals("2 queued for the agent's next step", summary(listOf(steer, handedOff), busy = true).title)
    }

    @Test
    fun aMixedQueueNamesTheTimingOfEachMessage() {
        val queue = summary(listOf(steer, followUp, handedOff), busy = true)
        assertEquals("3 queued", queue.title)
        assertEquals("Next step", queue.timing(steer))
        assertEquals("Next step", queue.timing(handedOff))
        assertEquals("After this turn", queue.timing(followUp))
        val sending = summary(listOf(steer, followUp), busy = true, sendNow = SendNow.Delivering)
        assertEquals("2 queued", sending.title)
        assertNull(sending.timing(followUp))
    }

    @Test
    fun stoppingDoesNotPromiseAnotherStepAndADeclinedSendKeepsTheOriginalSchedule() {
        val stopping = QueueSummary(ConversationState(queued = listOf(steer), busy = true, standing = AgentStanding.Stopping))
        assertEquals("1 queued", stopping.title)
        assertNull(stopping.sendNowLabel)
        val declined = summary(listOf(steer, followUp), busy = true, sendNow = SendNow.Declined)
        assertEquals("Next step", declined.timing(steer))
        assertEquals("The agent couldn’t take the queue early", sendNowCaption(SendNow.Declined))
    }

    @Test
    fun explicitTimingDistinguishesAutomaticDeliveryFromAHoldBetweenTurns() {
        fun title(timing: QueueTiming) = summary(listOf(steer.copy(timing = timing)), busy = false).title
        assertEquals("Queued for the next turn", title(QueueTiming.NextTurn))
        assertEquals("Queued for the agent's next step", title(QueueTiming.NextStep))
        assertEquals("Queued for after compaction", title(QueueTiming.AfterCompaction))
        assertEquals("1 queued, waiting for you", title(QueueTiming.Held))
        assertEquals("1 queued", title(QueueTiming.Unknown))
    }

    @Test
    fun aHeldQueueAndAnOlderComputerKeepTheirWording() {
        assertEquals("Queued for after this turn", summary(listOf(followUp), busy = true).title)
        assertEquals("2 queued for after this turn", summary(listOf(followUp, followUp), busy = true).title)
        assertEquals("2 queued, waiting for you", summary(listOf(followUp, followUp), busy = false).title)
        val withdrawn = steer.copy(timing = QueueTiming.Held)
        val held = summary(listOf(withdrawn, handedOff), busy = false)
        assertEquals("Waiting for you", held.timing(withdrawn))
        assertEquals("Next step", held.timing(handedOff))
        val future = QueuedMessage("future", timing = QueueTiming.Unknown)
        val mixedFuture = summary(listOf(steer, future), busy = true)
        assertEquals("2 queued", mixedFuture.title)
        assertEquals("Next step", mixedFuture.timing(steer))
        assertNull(mixedFuture.timing(future))
    }
}
