package dev.cagents.mobile.android

import android.speech.SpeechRecognizer
import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.input.TextFieldValue
import dev.cagents.mobile.android.ui.ConversationView
import dev.cagents.mobile.android.ui.DictationSplice
import dev.cagents.mobile.android.ui.SessionHeading
import dev.cagents.mobile.android.ui.askText
import dev.cagents.mobile.android.ui.chatModelLabel
import dev.cagents.mobile.android.ui.dictationError
import dev.cagents.mobile.android.ui.headingStatus
import dev.cagents.mobile.android.ui.heardSoFar
import dev.cagents.mobile.android.ui.partsShown
import dev.cagents.mobile.android.ui.photoLimitNote
import dev.cagents.mobile.android.ui.planProgress
import dev.cagents.mobile.android.ui.subagentsLabel
import dev.cagents.mobile.client.RemoteState
import dev.cagents.mobile.protocol.Activity
import dev.cagents.mobile.protocol.AgentStanding
import dev.cagents.mobile.protocol.Catalog
import dev.cagents.mobile.protocol.ConversationState
import dev.cagents.mobile.protocol.ModelChoice
import dev.cagents.mobile.protocol.PlanStatus
import dev.cagents.mobile.protocol.PlanStep
import dev.cagents.mobile.protocol.Session
import dev.cagents.mobile.protocol.SessionLimit
import dev.cagents.mobile.protocol.Subagent
import dev.cagents.mobile.protocol.ToolStatus
import dev.cagents.mobile.protocol.WaitingFor
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNotNull
import kotlin.test.assertNull
import kotlin.test.assertTrue

/** The conversation's bar and composer: what they say, and where dictated words go. */
class ConversationChromeTest {
    private fun subagent(id: String, status: ToolStatus = ToolStatus.Running, waiting: Boolean = false) =
        Subagent(id, status = status, waiting = waiting)

    @Test
    fun theBarSaysWhatTheSessionDoesInOneLine() {
        assertEquals(listOf("Working", "opus"), headingStatus("Working", emptyList(), "opus", provider = null))
        // A provider without a mark to lead the name is named instead.
        assertEquals(listOf("Idle", "gpt-5", "Pi"), headingStatus("Idle", emptyList(), "gpt-5", provider = "Pi"))
        assertEquals(
            listOf("Working", "3 subagents working", "opus"),
            headingStatus("Working", List(3) { subagent("a$it") }, "opus", provider = null),
        )
    }

    @Test
    fun whatDoesNotFitTheBarIsCountedRatherThanCutShort() {
        val parts = listOf("Working", "3 subagents working", "Opus 5.6", "on desk")
        // A character a unit: the whole line takes 50.
        fun shown(room: Int) = partsShown(parts, room) { it.length }
        assertEquals(4, shown(50))
        assertEquals(3, shown(49))
        // "Working · 3 subagents working  +2"
        assertEquals(2, shown(33))
        // What it does stays, however little room there is.
        assertEquals(1, shown(32))
        assertEquals(1, shown(3))
        assertEquals(0, partsShown(emptyList(), 10) { it.length })
    }

    @Test
    fun theMessageBoxSaysTheModelTheChatIsOn() {
        val catalog = Catalog(models = listOf(ModelChoice("opus", "Opus 4", listOf("low", "high"), defaultReasoning = "low")))
        assertEquals("Opus 4", chatModelLabel(catalog, ConversationState(model = "opus")))
        assertEquals("Opus 4 · High", chatModelLabel(catalog, ConversationState(model = "opus", reasoning = "high")))
        // One the computer doesn't list goes by its ID.
        assertEquals("sonnet", chatModelLabel(catalog, ConversationState(model = "sonnet")))
        // The default goes by the model it stands for, chosen or not, and never by the agent.
        val named = catalog.copy(models = catalog.models + ModelChoice("default", "Default (Opus 5.6)"))
        assertEquals("Opus 5.6", chatModelLabel(named, ConversationState()))
        assertEquals("Opus 5.6", chatModelLabel(named, ConversationState(model = "default")))
        assertEquals("Default model", chatModelLabel(catalog, ConversationState()))
        val unsaid = catalog.copy(models = listOf(ModelChoice("default", "Default (recommended)")))
        assertEquals("Default model", chatModelLabel(unsaid, ConversationState()))
        assertNull(chatModelLabel(Catalog(), ConversationState()))
    }

    @Test
    fun aFailedTurnIsSaidAndMarkedUntilTheNextOneWorks() {
        val idle = Session("s", provider = "claude", title = "Find the flaky test", activity = Activity.Idle)
        val failed = SessionHeading.of(idle, worktree = null, failed = true)
        assertTrue(failed.failed)
        assertEquals(listOf("Failed"), failed.status)
        val working = SessionHeading.of(idle.copy(activity = Activity.Working), worktree = null, failed = true)
        assertFalse(working.failed)
        assertEquals(listOf("Working"), working.status)
    }

    @Test
    fun aRefusedRestartIsMarkedWhileTheListStillSaysIdle() {
        val idle = Session("s", provider = "claude", activity = Activity.Idle)
        val view = ConversationView.of(RemoteState(sessions = listOf(idle)), "desk", "s")
        val stopped = ConversationState(activity = Activity.Idle, ready = true, standing = AgentStanding.Failed, error = "The agent couldn't start.")
        val failed = SessionHeading.of(view, stopped, worktree = null)
        assertEquals(listOf("Failed"), failed.status)
        assertTrue(failed.failed)
        val restarted = SessionHeading.of(view, stopped.copy(standing = null, error = null), worktree = null)
        assertEquals(listOf("Idle"), restarted.status)
        assertFalse(restarted.failed)
        val limited = SessionHeading.of(view, stopped, worktree = null, limit = "Out of usage until 18:00")
        assertEquals(listOf("Out of usage until 18:00"), limited.status)
        assertTrue(limited.limited)
        assertFalse(limited.failed)
        val offline = SessionHeading.of(view, stopped, worktree = null, listed = AgentStanding.NotConnected)
        assertEquals(listOf("Not connected"), offline.status)
        assertFalse(offline.failed)
    }

    @Test
    fun aChatOutOfUsageSaysUntilWhenAndHasNotFailed() {
        val idle = Session("s", provider = "claude", title = "Find the flaky test", activity = Activity.Idle)
        val view = ConversationView.of(RemoteState(sessions = listOf(idle)), "desk", "s")
        val limit = "Out of usage until 18:00"
        for (heading in listOf(
            SessionHeading.of(idle, worktree = null, limit = limit),
            SessionHeading.of(view, ConversationState(activity = Activity.Idle), worktree = null, limit = limit),
        )) {
            assertEquals(listOf(limit), heading.status)
            assertTrue(heading.limited)
            assertFalse(heading.failed)
        }
        for (heading in listOf(
            SessionHeading.of(idle.copy(activity = Activity.Working), worktree = null, limit = limit),
            SessionHeading.of(view, ConversationState(activity = Activity.Working), worktree = null, limit = limit),
        )) {
            assertEquals(listOf("Working"), heading.status)
            assertFalse(heading.limited)
        }
    }

    @Test
    fun aLimitIsSaidOverTheSubagentsThatGoOn() {
        val listed = Session("s", provider = "claude", title = "Find the flaky test", activity = Activity.Working, standing = AgentStanding.Limited)
        val view = ConversationView.of(RemoteState(sessions = listOf(listed)), "desk", "s")
        val limit = "Out of usage until 18:00"
        for (heading in listOf(
            SessionHeading.of(listed, worktree = null, limit = limit),
            SessionHeading.of(view, ConversationState(activity = Activity.Working, busy = true), worktree = null, limit = limit, listed = AgentStanding.Limited),
        )) {
            assertEquals(listOf(limit), heading.status)
            assertTrue(heading.limited)
            assertFalse(heading.usageWait)
        }
        val waiting = listed.copy(limit = SessionLimit(1_000, goesOn = true))
        val waitingView = ConversationView.of(RemoteState(sessions = listOf(waiting)), "desk", "s")
        val waitHeadline = "Waiting for usage until 18:00"
        for (heading in listOf(
            SessionHeading.of(waiting, worktree = null, limit = waitHeadline),
            SessionHeading.of(waitingView, ConversationState(activity = Activity.Working, busy = true), worktree = null, limit = waitHeadline, listed = AgentStanding.Limited),
        )) {
            assertEquals(listOf(waitHeadline), heading.status)
            assertTrue(heading.usageWait)
            assertFalse(heading.limited)
        }
    }

    @Test
    fun aConversationTheComputerLostIsNeitherAtWorkNorFailed() {
        val view = ConversationView.of(RemoteState(sessions = listOf(Session("s", provider = "claude"))), "desk", "s")
        for (activity in listOf(Activity.Idle, Activity.Working)) {
            val heading = SessionHeading.of(view, ConversationState(activity = activity), worktree = null, failed = true, listed = AgentStanding.NotConnected)
            assertEquals(listOf("Not connected"), heading.status)
            assertEquals(Activity.Unknown, heading.activity)
            assertFalse(heading.failed)
        }
        val asks = SessionHeading.of(view, ConversationState(activity = Activity.Waiting), worktree = null, listed = AgentStanding.NotConnected)
        assertEquals(Activity.Waiting, asks.activity)
    }

    @Test
    fun aConversationSaysWhereToDecideWhatItsAgentAskedToSave() {
        val says = "Decide on your computer: Save the command “Release notes”"
        val listed = Session("s", provider = "claude", activity = Activity.Waiting, waitingFor = WaitingFor.Approval, savedRequest = says)
        assertEquals(says, askText(listed))
        assertEquals(listOf(says), SessionHeading.of(listed, worktree = null).status)
        val view = ConversationView.of(RemoteState(sessions = listOf(listed)), "desk", "s")
        for (activity in listOf(Activity.Idle, Activity.Working)) {
            val heading = SessionHeading.of(view, ConversationState(activity = activity), worktree = null, failed = true)
            assertEquals(listOf(says), heading.status)
            assertEquals(Activity.Waiting, heading.activity)
            assertTrue(heading.asksPermission)
            assertFalse(heading.failed)
        }
        // What the conversation asks can be answered here, so it comes first.
        val asks = SessionHeading.of(view, ConversationState(activity = Activity.Waiting), worktree = null)
        assertFalse(says in asks.status)
        val decided = ConversationView.of(RemoteState(sessions = listOf(listed.copy(activity = Activity.Idle, waitingFor = null, savedRequest = null))), "desk", "s")
        assertEquals(listOf("Idle"), SessionHeading.of(decided, ConversationState(activity = Activity.Idle), worktree = null).status)
    }

    @Test
    fun aConversationSaysThatItStartsStopsOrLeftSomethingRunning() {
        val view = ConversationView.of(RemoteState(sessions = listOf(Session("s", provider = "claude"))), "desk", "s")
        fun status(state: ConversationState) = SessionHeading.of(view, state, worktree = null)
        assertEquals(listOf("Starting"), status(ConversationState(activity = Activity.Idle, standing = AgentStanding.Starting)).status)
        assertEquals(listOf("Stopping"), status(ConversationState(activity = Activity.Working, busy = true, standing = AgentStanding.Stopping)).status)
        val left = status(ConversationState(activity = Activity.Idle, standing = AgentStanding.LeftRunning, background = "Running a dev server"))
        assertEquals(listOf("Running a dev server"), left.status)
        assertTrue(left.background)
        assertEquals(listOf("Idle"), status(ConversationState(activity = Activity.Idle)).status)
    }

    @Test
    fun subagentsAreCountedAsTheDesktopCountsThem() {
        assertNull(subagentsLabel(emptyList()))
        // Finished ones aren't counted.
        assertNull(subagentsLabel(listOf(subagent("done", ToolStatus.Succeeded))))
        assertEquals("1 subagent working", subagentsLabel(listOf(subagent("a"))))
        assertEquals("1 subagent waiting", subagentsLabel(listOf(subagent("a", waiting = true))))
        assertEquals(
            "2 subagents working · 1 waiting",
            subagentsLabel(listOf(subagent("a"), subagent("b"), subagent("c", waiting = true))),
        )
    }

    @Test
    fun thePlanSaysHowFarItHasCome() {
        assertEquals(
            "1 of 3",
            planProgress(listOf(PlanStep("a", PlanStatus.Done), PlanStep("b", PlanStatus.Active), PlanStep("c", PlanStatus.Pending))),
        )
    }

    @Test
    fun dictatedWordsGoInAtTheCaretSpacedAsTyped() {
        val splice = DictationSplice.at(TextFieldValue("Fix the header and", TextRange(18)))
        assertEquals(TextFieldValue("Fix the header and the footer", TextRange(29)), splice.with("the footer"))
        // Nothing heard leaves the field as it was.
        assertEquals(TextFieldValue("Fix the header and", TextRange(18)), splice.with(""))
    }

    @Test
    fun dictationReplacesTheSelectionAndKeepsWhatFollows() {
        val splice = DictationSplice.at(TextFieldValue("Make it red, please", TextRange(8, 11)))
        assertEquals(TextFieldValue("Make it blue, please", TextRange(12)), splice.with("blue"))
        val start = DictationSplice.at(TextFieldValue("then deploy", TextRange(0)))
        assertEquals(TextFieldValue("Run the tests then deploy", TextRange(13)), start.with("Run the tests"))
    }

    @Test
    fun eachUtteranceFollowsTheLast() {
        assertEquals("one two three", heardSoFar(listOf("one", " two "), "three"))
        assertEquals("one", heardSoFar(listOf("one", ""), ""))
    }

    @Test
    fun hearingNothingListensAgainButAFailureSaysWhy() {
        assertNull(dictationError(SpeechRecognizer.ERROR_NO_MATCH))
        assertNull(dictationError(SpeechRecognizer.ERROR_SPEECH_TIMEOUT))
        assertNotNull(dictationError(SpeechRecognizer.ERROR_INSUFFICIENT_PERMISSIONS))
        assertNotNull(dictationError(SpeechRecognizer.ERROR_NETWORK))
    }

    @Test
    fun aPhotoLeftOutSaysHowManyFit() {
        assertEquals("Up to 5 photos go with one message.", photoLimitNote(5))
        assertEquals("One photo goes with a message here.", photoLimitNote(1))
    }
}
