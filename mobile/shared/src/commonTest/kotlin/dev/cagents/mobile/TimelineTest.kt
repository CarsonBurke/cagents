package dev.cagents.mobile

import dev.cagents.mobile.client.StepGlyph
import dev.cagents.mobile.client.TimelineMemo
import dev.cagents.mobile.client.TimelineRow
import dev.cagents.mobile.client.TranscriptRow
import dev.cagents.mobile.client.ago
import dev.cagents.mobile.client.conversationTimeline
import dev.cagents.mobile.client.elapsed
import dev.cagents.mobile.client.leavesBehind
import dev.cagents.mobile.client.stepLine
import dev.cagents.mobile.client.timeline
import dev.cagents.mobile.protocol.ChangeKind
import dev.cagents.mobile.protocol.CommandAction
import dev.cagents.mobile.protocol.Activity
import dev.cagents.mobile.protocol.AgentStanding
import dev.cagents.mobile.protocol.ConversationState
import dev.cagents.mobile.protocol.DeliveryKind
import dev.cagents.mobile.protocol.FileChange
import dev.cagents.mobile.protocol.Item
import dev.cagents.mobile.protocol.ItemBody
import dev.cagents.mobile.protocol.NEWER_ITEMS
import dev.cagents.mobile.protocol.PlanStatus
import dev.cagents.mobile.protocol.PlanStep
import dev.cagents.mobile.protocol.Role
import dev.cagents.mobile.protocol.StepTally
import dev.cagents.mobile.protocol.StepTitle
import dev.cagents.mobile.protocol.ToolStatus
import dev.cagents.mobile.protocol.TurnEnd
import dev.cagents.mobile.protocol.TurnOutcome
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertIs
import kotlin.test.assertNotSame
import kotlin.test.assertSame
import kotlin.test.assertTrue

class TimelineTest {
    private var next = 0
    private fun id() = "i${next++}"

    private fun user(text: String) = Item(id(), Role.User, ItemBody.Text(text))
    private fun said(text: String, commentary: Boolean = false) = Item(id(), Role.Assistant, ItemBody.Text(text, commentary = commentary))
    private fun thought(text: String) = Item(id(), Role.Assistant, ItemBody.Text(text, thinking = true))
    private fun run(command: String, status: ToolStatus = ToolStatus.Succeeded, action: CommandAction = CommandAction.Run, startedAt: Long? = null, at: Long? = null) =
        Item(id(), Role.Assistant, ItemBody.Command(command = command, action = action, status = status), startedAt = startedAt, at = at)
    private fun read(path: String) = Item(id(), Role.Assistant, ItemBody.Command(label = path, command = "cat $path", action = CommandAction.Read, status = ToolStatus.Succeeded))
    private fun edit(vararg paths: String, status: ToolStatus = ToolStatus.Succeeded, added: Long = 1, removed: Long = 0) =
        Item(id(), Role.Assistant, ItemBody.Changes(paths.map { FileChange(it, ChangeKind.Updated, addedLines = added, removedLines = removed) }, status))
    private fun tool(name: String, status: ToolStatus = ToolStatus.Succeeded) = Item(id(), Role.Assistant, ItemBody.Tool(name = name, status = status))

    private fun rows(vararg items: Item) = items.map(TranscriptRow::Of)
    private fun group(vararg items: Item, planShown: Boolean = false) = timeline(rows(*items), planShown)
    private fun summaries(rows: List<TimelineRow>) = rows.filterIsInstance<TimelineRow.Steps>().map { it.summary }

    @Test
    fun stepsFoldBeneathOneLineAndTheAnswerFollows() {
        val rows = group(user("Fix it"), run("cargo test"), read("src/lib.rs"), run("cargo build"), said("Fixed."))
        assertEquals(listOf("Prompt", "Steps", "Prose"), rows.map { it::class.simpleName })
        assertEquals("Ran 2 commands, read a file", (rows[1] as TimelineRow.Steps).summary)
    }

    @Test
    fun aStepAfterNarrationStartsTheNextGroup() {
        val rows = group(run("ls"), run("cargo test"), said("Now the build.", commentary = true), run("cargo build"), run("cargo doc"))
        assertEquals(listOf("Steps", "Prose", "Steps"), rows.map { it::class.simpleName })
    }

    @Test
    fun aThoughtAmongStepsIsOneOfThemAndDoesNotSplitTheGroup() {
        val rows = group(run("ls"), thought("Maybe the tests"), run("cargo test"))
        val steps = assertIs<TimelineRow.Steps>(rows.single())
        assertEquals(3, steps.steps.size)
        assertEquals("Ran 2 commands", steps.summary)
    }

    @Test
    fun aLoneStepIsItsOwnRow() {
        val rows = group(run("cargo test"), said("Done."))
        assertIs<TimelineRow.Step>(rows[0])
        assertIs<TimelineRow.Prose>(rows[1])
    }

    @Test
    fun failuresAndRefusalsFollowTheLine() {
        assertEquals(
            listOf("Ran 3 commands · 1 failed"),
            summaries(group(run("a"), run("b", ToolStatus.Failed), run("c"))),
        )
        assertEquals(
            listOf("Tried to run 2 commands · all denied"),
            summaries(group(run("a", ToolStatus.Denied), run("b", ToolStatus.Denied))),
        )
        val failed = group(edit("a.rs", status = ToolStatus.Failed), edit("a.rs", status = ToolStatus.Failed), run("ok"))
        assertEquals(listOf("Made 2 edits to a file, ran a command · 2 failed"), summaries(failed))
        assertEquals(StepGlyph.PartlyFailed, failed.filterIsInstance<TimelineRow.Steps>().single().glyph)
    }

    @Test
    fun aRunningGroupSaysWhatIsInFlightWithoutAnEnding() {
        val mixed = group(run("a"), run("b", ToolStatus.Running)).single() as TimelineRow.Steps
        assertEquals(StepGlyph.Running, mixed.glyph)
        assertEquals("Ran 1 command, running 1", mixed.summary)

        val allRunning = group(run("a", ToolStatus.Running), run("b", ToolStatus.Running)).single() as TimelineRow.Steps
        assertEquals(StepGlyph.Running, allRunning.glyph)
        assertEquals("Running 2 commands", allRunning.summary)
    }

    @Test
    fun theComputersTallyAndCountWinOverTheKind() {
        val many = Item(id(), Role.Assistant, ItemBody.Tool("Read", status = ToolStatus.Succeeded), step = StepTitle("Read", "3 files", tally = StepTally.Read, count = 3))
        val search = Item(id(), Role.Assistant, ItemBody.Tool("Grep", status = ToolStatus.Succeeded), step = StepTitle("Searched", "for drift", tally = StepTally.Search))
        assertEquals(listOf("Read 3 files, searched"), summaries(group(many, search)))
        assertEquals("Read 3 files", stepLine(many).line)
    }

    @Test
    fun withoutTitlesAToolStillReadsLikeTheDesktop() {
        assertEquals("linear · get_issue", stepLine(tool("mcp__linear__get_issue")).line)
        assertEquals("Edited src/a.rs", stepLine(edit("src/a.rs")).line)
        assertEquals("Tried to run rm -rf /", stepLine(run("rm -rf /", ToolStatus.Denied)).line)
    }

    @Test
    fun successfulEditsShowAsCardsWithTheirLinesSummed() {
        val rows = group(run("ls"), edit("a.rs", added = 3, removed = 1), edit("a.rs", "b.rs", added = 2), said("Done."))
        assertEquals(listOf("Step", "Edits", "Prose"), rows.map { it::class.simpleName })
        val files = (rows[1] as TimelineRow.Edits).files
        assertEquals(listOf("a.rs", "b.rs"), files.map { it.change.path })
        assertEquals(5L, files[0].change.addedLines)
        assertEquals(1L, files[0].change.removedLines)
    }

    @Test
    fun theCallsThatKeepThePlanHideWhileThePlanShows() {
        val plan = tool("TodoWrite")
        assertEquals(listOf("Step"), group(plan, run("a"), planShown = true).map { it::class.simpleName })
        assertEquals(listOf("Steps"), group(plan, run("a"), planShown = false).map { it::class.simpleName })
        // A failed one still shows: it says something the plan doesn't.
        assertEquals(listOf("Steps"), group(tool("TodoWrite", ToolStatus.Failed), run("a"), planShown = true).map { it::class.simpleName })
    }

    @Test
    fun aGroupSpansItsFirstStartToItsLastWord() {
        val steps = group(run("a", startedAt = 1_000, at = 3_000), run("b", startedAt = 2_000, at = 9_000)).single() as TimelineRow.Steps
        assertEquals(1_000L, steps.startedAt)
        assertEquals(9_000L, steps.endedAt)
    }

    @Test
    fun aWorkingTurnSaysWhatItDoesUnlessARowAlreadySpins() {
        val thinking = conversationTimeline(rows(user("Go"), thought("Hmm")), ConversationState(busy = true))
        assertEquals(TimelineRow.Working("Thinking"), thinking.last())
        val answering = conversationTimeline(rows(user("Go"), said("So far")), ConversationState(busy = true))
        assertEquals(TimelineRow.Working("Responding"), answering.last())
        val spinning = conversationTimeline(rows(user("Go"), run("a", ToolStatus.Running)), ConversationState(busy = true))
        assertTrue(spinning.none { it is TimelineRow.Working })
        val plan = ConversationState(busy = true, plan = listOf(PlanStep("x", PlanStatus.Active)))
        assertEquals(listOf("Prompt", "Working"), conversationTimeline(rows(user("Go"), tool("TodoWrite")), plan).map { it::class.simpleName })
    }

    @Test
    fun aTurnThatStopsOrWaitsForTheBackgroundSaysThat() {
        val said = rows(user("Go"), said("So far"))
        val stopping = ConversationState(activity = Activity.Working, busy = true, standing = AgentStanding.Stopping)
        assertEquals(TimelineRow.Working("Stopping"), conversationTimeline(said, stopping).last())
        val waits = ConversationState(activity = Activity.Working, busy = true, standing = AgentStanding.Background, background = "Running cargo test")
        assertEquals(TimelineRow.Working("Running cargo test"), conversationTimeline(said, waits).last())
        // Nothing of its turn goes on.
        val left = waits.copy(activity = Activity.Idle, busy = false, standing = AgentStanding.LeftRunning)
        assertTrue(conversationTimeline(said, left).none { it is TimelineRow.Working })
    }

    @Test
    fun anErrorAndHowTheTurnEndedCloseTheConversation() {
        val state = ConversationState(error = "The model is overloaded", finished = TurnEnd(TurnOutcome.Failed, 5_000))
        val rows = conversationTimeline(rows(user("Go")), state)
        assertEquals(TimelineRow.Failure("The model is overloaded"), rows[1])
        assertEquals(TimelineRow.Ended(TurnOutcome.Failed, 5_000), rows[2])
        // While it works, it hasn't ended.
        assertTrue(conversationTimeline(rows(user("Go")), state.copy(busy = true)).none { it is TimelineRow.Ended })
    }

    @Test
    fun durationsAndAgesReadLikeTheDesktops() {
        assertEquals(null, elapsed(999))
        assertEquals("12s", elapsed(12_400))
        assertEquals("1m 20s", elapsed(80_000))
        val now = 10_000_000L
        val clock = { _: Long -> "09:41" }
        assertEquals("just now", ago(now - 30_000, now, clock))
        assertEquals("5 min ago", ago(now - 300_000, now, clock))
        assertEquals("1 hour ago", ago(now - 4_000_000, now, clock))
        assertEquals("09:41", ago(0, 100_000_000, clock))
    }

    @Test
    fun theThoughtThatLedToAStepGoesWithIt() {
        // Before the first step: drawn in the strip, ahead of it.
        val first = group(user("Go"), thought("Start with the tests"), run("cargo test"))
        val strip = assertIs<TimelineRow.Steps>(first[1])
        assertEquals(listOf("Prompt", "Steps"), first.map { it::class.simpleName })
        assertIs<ItemBody.Text>(strip.steps.first().body)
        assertEquals("Ran cargo test", strip.summary)
        // After narration: it opens the next group rather than trailing the words.
        val next = group(run("a"), said("Now the build.", commentary = true), thought("Release mode"), run("b"))
        assertEquals(listOf("Step", "Prose", "Steps"), next.map { it::class.simpleName })
    }

    @Test
    fun emptyTextNeitherShowsNorSplitsAGroup() {
        val rows = group(run("a"), said(""), run("b"))
        assertEquals(listOf("Steps"), rows.map { it::class.simpleName })
    }

    @Test
    fun thoughtsBesideOnlyEditCardsReadAsProse() {
        val rows = group(edit("a.rs"), thought("And the other"), edit("b.rs"))
        assertTrue(summaries(rows).isEmpty())
        assertEquals(listOf("Prose", "Edits"), rows.map { it::class.simpleName })
    }

    @Test
    fun aGroupStandsAsItsLastStepEndedUnlessOneFailed() {
        val waitedThenDone = group(run("a", ToolStatus.Waiting), run("b")).single() as TimelineRow.Steps
        assertEquals(StepGlyph.Succeeded, waitedThenDone.glyph)
        val stoppedThenSearched = group(run("a", ToolStatus.Stopped), Item(id(), Role.Assistant, ItemBody.WebSearch("drift"))).single() as TimelineRow.Steps
        assertEquals(StepGlyph.Stopped, stoppedThenSearched.glyph)
        val searches = group(Item(id(), Role.Assistant, ItemBody.WebSearch("a")), Item(id(), Role.Assistant, ItemBody.WebSearch("b"))).single() as TimelineRow.Steps
        assertEquals(StepGlyph.None, searches.glyph)
        assertEquals("Searched the web 2 times", searches.summary)
    }

    @Test
    fun aFileAddedThenDeletedSaysSoAndOpensItsFirstEdit() {
        val added = Item(id(), Role.Assistant, ItemBody.Changes(listOf(FileChange("n.rs", ChangeKind.Added, addedLines = 3)), ToolStatus.Succeeded))
        val deleted = Item(id(), Role.Assistant, ItemBody.Changes(listOf(FileChange("n.rs", ChangeKind.Deleted, removedLines = 3)), ToolStatus.Succeeded))
        val file = (group(added, deleted).single() as TimelineRow.Edits).files.single()
        assertTrue(file.discarded)
        assertEquals(ChangeKind.Deleted, file.change.change)
        assertEquals(added.id, file.item)
    }

    @Test
    fun aStoppedTurnSaysSoOnce() {
        fun notice(summary: String) = Item(id(), Role.System, ItemBody.Delivery(DeliveryKind.Notice, summary = summary))
        val stopped = notice("You stopped this turn")
        val state = ConversationState(finished = TurnEnd(TurnOutcome.Stopped, 1))
        assertEquals(
            listOf(TimelineRow.Ended(TurnOutcome.Stopped, 1, "You stopped this turn")),
            conversationTimeline(rows(user("Go"), stopped), state).drop(1),
        )
        // It stays where it happened once the chat goes on, and other notices always stay.
        assertEquals(TimelineRow.Prose(stopped), conversationTimeline(rows(user("Go"), stopped, user("Again")), state.copy(busy = true))[1])
        val other = notice("Agent \"Review\" finished")
        assertEquals(
            listOf(TimelineRow.Prose(other), TimelineRow.Ended(TurnOutcome.Stopped, 1)),
            conversationTimeline(rows(user("Go"), other), state).drop(1),
        )
        // One that came after the stop doesn't make it say so twice.
        assertEquals(
            listOf(TimelineRow.Prose(other), TimelineRow.Ended(TurnOutcome.Stopped, 1, "You stopped this turn")),
            conversationTimeline(rows(user("Go"), stopped, other), state).drop(1),
        )
        // Nor does an earlier turn's stop say how this one ended.
        assertEquals(
            listOf(TimelineRow.Prose(stopped), TimelineRow.Ended(TurnOutcome.Stopped, 1)),
            conversationTimeline(rows(user("Go"), stopped, user("Again")), state).filterNot { it is TimelineRow.Prompt },
        )
    }

    @Test
    fun aNoticeBesideAFinishedTurnLeavesItsOutcomeToTheComputer() {
        val rows = conversationTimeline(rows(user("Go")), ConversationState(error = "Your message wasn't sent.", finished = TurnEnd(TurnOutcome.Finished, 1)))
        assertEquals(TimelineRow.Failure("Your message wasn't sent."), rows[rows.size - 2])
        assertEquals(TimelineRow.Ended(TurnOutcome.Finished, 1), rows.last())
    }

    private fun refused(body: String, from: String = "provider-error:codex") =
        Item(id(), Role.System, ItemBody.Delivery(DeliveryKind.Notice, from = from, sender = "Codex", summary = "Provider request failed", body = body))

    private fun kinds(state: ConversationState, vararg items: Item) =
        conversationTimeline(rows(*items), state).map { it::class.simpleName }

    @Test
    fun aFailureIsSaidOnceWhetherItsItemOrTheErrorCameFirst() {
        val ended = ConversationState(finished = TurnEnd(TurnOutcome.Failed, 1))
        val standing = ended.copy(error = "Usage limit reached.")
        val item = refused("Usage limit reached.")
        assertEquals(listOf("Prompt", "Prose", "Ended"), kinds(ended, user("Go"), item))
        assertEquals(listOf("Prompt", "Failure", "Ended"), kinds(standing, user("Go")))
        val both = conversationTimeline(rows(user("Go"), said("On it."), item), standing)
        assertEquals(listOf("Prompt", "Prose", "Failure", "Ended"), both.map { it::class.simpleName })
        assertEquals("On it.", ((both[1] as TimelineRow.Prose).item.body as ItemBody.Text).text)
    }

    @Test
    fun aFailureThatAlsoSaysWhatToDoKeepsThat() {
        val error = "Claude sign-in expired. Sign in to the account on your computer to continue."
        val rows = conversationTimeline(
            rows(user("Go"), refused("Claude sign-in expired.", from = "provider-error:claude")),
            ConversationState(error = error),
        )
        assertEquals(listOf("Prompt", "Failure"), rows.map { it::class.simpleName })
        assertEquals(TimelineRow.Failure(error), rows.last())
    }

    @Test
    fun anErrorHidesNoOtherFailureOrNotice() {
        val state = ConversationState(error = "Usage limit reached.")
        // Another failure of the same turn, and the same one of an earlier turn.
        assertEquals(listOf("Prompt", "Prose", "Failure"), kinds(state, user("Go"), refused("Stream closed.")))
        assertEquals(listOf("Prompt", "Prose", "Prompt", "Failure"), kinds(state, user("Go"), refused("Usage limit reached."), user("Again")))
        // Words no provider reported as its failure.
        assertEquals(listOf("Prompt", "Prose", "Failure"), kinds(state, user("Go"), refused("Usage limit reached.", from = "tests")))
    }

    @Test
    fun newerMessagesLeftOutAreARowThatLeadsToThem() {
        val left = Item(NEWER_ITEMS, Role.System, ItemBody.Text("Newer messages aren't shown here."))
        val shown = conversationTimeline(rows(user("Go"), said("So"), left), ConversationState(busy = true, hasLater = true))
        assertEquals(listOf("Prompt", "Prose", "Newer", "Working"), shown.map { it::class.simpleName })
        val newest = conversationTimeline(rows(user("Go"), said("So")), ConversationState(busy = true))
        assertTrue(newest.none { it is TimelineRow.Newer })
    }

    @Test
    fun onlySomeoneAtTheEndIsTakenOnToTheNewestMessages() {
        val whole = ConversationState()
        val full = ConversationState(hasLater = true)
        // Sending follows the end again, and then the message finds no room.
        assertFalse(whole.leavesBehind(leftOut = false, following = true))
        assertTrue(full.leavesBehind(leftOut = false, following = true))
        assertFalse(full.leavesBehind(leftOut = true, following = true), "asked for once, or a place that moved back")
        assertFalse(full.leavesBehind(leftOut = false, following = false), "scrolled up since")
    }

    @Test
    fun theMemoKeepsRowsThatDidNotChange() {
        val memo = TimelineMemo()
        val prompt = user("Go")
        val step = run("a")
        val first = memo.keep(group(prompt, step, said("So")))
        val second = memo.keep(group(prompt, step, said("So far")))
        assertSame(first[0], second[0])
        assertSame(first[1], second[1])
        assertNotSame(first[2], second[2])
    }

    @Test
    fun aStepAfterAnUnansweredRunningGroupKeepsTheOneSpinner() {
        val rows = conversationTimeline(rows(user("Go"), run("a", ToolStatus.Running), edit("a.rs")), ConversationState(busy = true))
        assertTrue(rows.none { it is TimelineRow.Working })
    }
}
