package dev.cagents.mobile

import dev.cagents.mobile.client.Folds
import dev.cagents.mobile.client.StepGlyph
import dev.cagents.mobile.client.TimelineMemo
import dev.cagents.mobile.client.TimelineRow
import dev.cagents.mobile.client.TranscriptRow
import dev.cagents.mobile.client.WorkShown
import dev.cagents.mobile.client.ago
import dev.cagents.mobile.client.conversationTimeline
import dev.cagents.mobile.client.elapsed
import dev.cagents.mobile.client.leavesBehind
import dev.cagents.mobile.client.stepLine
import dev.cagents.mobile.client.stepStatus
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
import dev.cagents.mobile.protocol.PendingRequest
import dev.cagents.mobile.protocol.PlanStatus
import dev.cagents.mobile.protocol.PlanStep
import dev.cagents.mobile.protocol.QueuedMessage
import dev.cagents.mobile.protocol.RequestKind
import dev.cagents.mobile.protocol.Role
import dev.cagents.mobile.protocol.SendNow
import dev.cagents.mobile.protocol.StepTally
import dev.cagents.mobile.protocol.StepTitle
import dev.cagents.mobile.protocol.Subagent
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
    fun theThoughtATurnWithoutAnAnswerEndedOnFollowsItsSteps() {
        val last = thought("It was the cache")
        val work = arrayOf(user("Fix it"), run("a"), thought("Maybe the tests"), run("b"), last)
        val shown = listOf("Prompt", "Steps", "Prose")
        val stopped = timeline(rows(*work), over = true)
        assertEquals(shown, stopped.map { it::class.simpleName })
        assertEquals(TimelineRow.Prose(last), stopped.last())
        // It stays once the person goes on, and a lone step leaves it out too.
        assertEquals(shown + "Prompt", conversation(*work, user("Go on")).map { it::class.simpleName })
        assertEquals(listOf("Step", "Prose"), timeline(rows(run("a"), last), over = true).map { it::class.simpleName })
        // So it does once a helper's report sets the agent to work after a stop.
        val stop = Item(id(), Role.System, ItemBody.Delivery(DeliveryKind.Notice, summary = "You stopped this turn"))
        val report = Item(id(), Role.User, ItemBody.Delivery(DeliveryKind.Report, from = "helper", body = "Done"))
        assertEquals(TimelineRow.Prose(last), group(*work, stop, report, run("c"))[2])
        // At work, or answered, it is one of the steps.
        assertEquals(listOf("Prompt", "Steps"), group(*work).map { it::class.simpleName })
        assertEquals(4, (timeline(rows(*work, said("Fixed.")), over = true)[1] as TimelineRow.Steps).steps.size)
        // Only what came after the last edit was the last of it.
        val edited = edit("a.kt")
        val led = thought("The cache key is wrong")
        for (steps in listOf(arrayOf(led, edited), arrayOf(run("a"), led, edited))) {
            assertEquals(timeline(rows(*steps)), timeline(rows(*steps), over = true))
        }
        val after = timeline(rows(run("a"), led, edited, last), over = true)
        assertEquals(listOf("Steps", "Edits", "Prose"), after.map { it::class.simpleName })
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
    fun aReopenedChatAtRestSaysWhenItWasLastActiveAndHidesItWhileActive() {
        val at = 1_700_000_000_000L
        val settled = ConversationState(activity = Activity.Idle, ready = true, lastActive = at)
        val shown = conversationTimeline(rows(user("Go"), said("Done.")), settled)
        assertEquals(TimelineRow.LastActive(at), shown.last())
        assertTrue(shown.none { it is TimelineRow.Ended })

        val request = PendingRequest("r1", RequestKind.Question, "Continue?", "")
        val queued = QueuedMessage("q1", "Next")
        for (state in listOf(
            settled.copy(busy = true),
            settled.copy(requests = listOf(request)),
            settled.copy(queued = listOf(queued)),
            settled.copy(sendNow = SendNow.Requested),
            settled.copy(hasLater = true),
            settled.copy(loadingEarlier = true),
            settled.copy(error = "Login required"),
            settled.copy(finished = TurnEnd(TurnOutcome.Finished, at + 1)),
        )) {
            assertTrue(
                conversationTimeline(rows(user("Go"), said("Done.")), state).none { it is TimelineRow.LastActive },
                "$state",
            )
        }
        assertTrue(
            conversationTimeline(rows(user("Go"), said("Done.")), settled, sending = true).none { it is TimelineRow.LastActive },
        )
    }

    @Test
    fun durationsAndAgesReadLikeTheDesktops() {
        assertEquals(null, elapsed(999))
        assertEquals("12s", elapsed(12_400))
        assertEquals("1m 20s", elapsed(80_000))
        assertEquals("1h 5m", elapsed(65 * 60_000L + 30_000))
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

    private fun sent(text: String, from: String = "tester", kind: DeliveryKind = DeliveryKind.Message) =
        Item(id(), Role.User, ItemBody.Delivery(kind, from = from, body = text))
    private fun kinds(rows: List<TimelineRow>) = rows.map { it::class.simpleName }
    private fun conversation(vararg items: Item, busy: Boolean = false, open: Boolean = false) =
        conversationTimeline(
            rows(*items),
            ConversationState(busy = busy),
            object : Folds {
                override fun open(key: String, hide: List<TimelineRow>) = open
                override fun settled(key: String) = false
            },
        )

    @Test
    fun theWorkBehindAnEarlierAnswerGoesUnderOneLine() {
        val ask = user("Fix it").copy(at = 1_000)
        val items = arrayOf(
            ask, said("Looking."), run("cargo test"), read("src/lib.rs"), said("Found it."), edit("src/lib.rs"), said("Fixed.").copy(startedAt = 843_000),
            user("And the docs?"), said("On it."), run("ls"), read("README.md"), said("Done."),
        )
        val folded = conversation(*items)
        assertEquals(listOf("Prompt", "Worked", "Prose", "Prompt", "Prose", "Steps", "Prose"), kinds(folded))
        val line = folded[1] as TimelineRow.Worked
        assertEquals("Edited a file, ran a command, read a file", line.summary)
        assertEquals(842_000, line.tookMs)
        assertFalse(line.open)
        // Open, everything it stands for follows it.
        val shown = conversation(*items, open = true)
        assertEquals(timeline(rows(*items)), shown.filterNot { it is TimelineRow.Worked })
        assertTrue((shown[1] as TimelineRow.Worked).open)
    }

    @Test
    fun whatIsNewestStillGoingOnOrOneLineAlreadyDoesNotFold() {
        val one = arrayOf(user("Fix it"), run("a"), run("b"), said("Fixed."))
        assertFalse(conversation(*one, user("Thanks")).any { it is TimelineRow.Worked })
        // Edit cards are part of their group.
        assertFalse(conversation(user("Fix it"), run("a"), edit("b"), said("Fixed."), user("Thanks")).any { it is TimelineRow.Worked })
        val going = arrayOf(user("Fix it"), said("Looking."), run("a", ToolStatus.Running), said("Meanwhile."))
        assertFalse(conversation(*going, user("Thanks"), busy = true).any { it is TimelineRow.Worked })
        // Unanswered, while the agent works: the next message may have joined that work.
        val unanswered = arrayOf(user("Fix it"), thought("Hm"), run("a"), sent("Done"), user("And the docs"))
        assertFalse(conversation(*unanswered, busy = true).any { it is TimelineRow.Worked })
        assertTrue(conversation(*unanswered).any { it is TimelineRow.Worked })
    }

    @Test
    fun whatOtherAgentsSendFoldsWithTheWorkButNotTheAnswerBeforeIt() {
        val answer = said("Fixed. The tester is still checking.")
        val last = said("The tester agrees.")
        val rows = conversation(
            user("Fix it"), said("Looking."), run("a"), answer, sent("All 12 pass"), run("b"), run("c"), last, user("Thanks"),
        )
        assertEquals(listOf("Prompt", "Worked", "Prose", "Prose", "Prompt"), kinds(rows))
        assertEquals(listOf(answer, last), rows.filterIsInstance<TimelineRow.Prose>().map { it.item })
        // One that arrives after the answer stays beneath it.
        val after = conversation(user("Fix it"), said("Looking."), run("a"), run("b"), sent("Hi"), last, sent("Bye"), user("Thanks"))
        assertEquals(listOf("Prompt", "Worked", "Prose", "Prompt", "Prompt"), kinds(after))
    }

    @Test
    fun theLineCountsTheTimeWorkedAndNotTheWaitBetween() {
        fun took(stopped: Long?, reported: Long = 160_000) = conversation(
            user("Fix it").copy(at = 0), run("a").copy(at = 2_000), run("b").copy(at = 159_000), said("Fixed.").copy(at = stopped),
            sent("All pass").copy(at = reported), run("c").copy(at = 165_000), said("All pass.").copy(at = 180_000), user("Thanks"),
        ).filterIsInstance<TimelineRow.Worked>().single().tookMs
        assertEquals(80_000, took(stopped = 60_000))
        assertEquals(180_000, took(stopped = 60_000, reported = 50_000))
        // Without the time the agent stopped, its wait can't be told from its work.
        assertEquals(null, took(stopped = null))
    }

    @Test
    fun aStopStaysInViewAndAFailureIsCounted() {
        val stop = Item(id(), Role.System, ItemBody.Delivery(DeliveryKind.Notice, summary = "You stopped this turn"))
        val rows = conversation(user("Fix it"), sent("Hi"), run("a", ToolStatus.Failed), run("b"), stop, user("Again"))
        assertEquals(listOf("Prompt", "Worked", "Prose", "Prompt"), kinds(rows))
        val line = rows[1] as TimelineRow.Worked
        assertEquals("Ran 2 commands · 1 failed", line.summary)
        assertEquals(StepGlyph.PartlyFailed, line.glyph)
        assertEquals(TimelineRow.Prose(stop), rows[2])
    }

    @Test
    fun workBeingReadStaysWhenAMessageFollowsIt() {
        val items = arrayOf(user("Fix it"), said("Looking."), run("a"), run("b"), said("Fixed."))
        val next = arrayOf(*items, user("Thanks"))
        fun worked(rows: List<TimelineRow>) = rows.filterIsInstance<TimelineRow.Worked>().single()
        fun after(reading: Boolean, chosen: Map<String, Boolean> = emptyMap()) = WorkShown().run {
            timeline(rows(*items), ConversationState(), emptyMap(), reading)
            timeline(rows(*next), ConversationState(), emptyMap(), reading)
            // At the end again, it stays as it was.
            worked(timeline(rows(*next), ConversationState(), chosen, reading = false))
        }
        assertTrue(after(reading = true).open)
        assertFalse(after(reading = false).open)
        // The person's own choice comes first.
        assertFalse(after(reading = true, mapOf(after(true).key to false)).open)
        // One only now loaded has nothing to keep.
        assertFalse(worked(WorkShown().timeline(rows(*next), ConversationState(), emptyMap(), reading = true)).open)
    }

    @Test
    fun aPictureTheAgentShowedIsPartOfItsAnswer() {
        val picture = Item(id(), Role.Assistant, ItemBody.Image())
        val words = said("Here it is.")
        fun prose(vararg end: Item) = conversation(user("Draw an icon"), said("Drawing it now."), run("a"), run("b"), *end, user("Thanks"))
            .also { assertEquals("Worked", it[1]::class.simpleName) }
            .filterIsInstance<TimelineRow.Prose>().map { it.item }
        assertEquals(listOf(picture, words), prose(picture, words))
        assertEquals(listOf(picture), prose(picture))
    }

    @Test
    fun workWithoutAnAnswerFoldsOnceItIsKnownToHaveEnded() {
        val work = arrayOf(user("Fix it"), thought("Hm"), run("a"), sent("Done"))
        fun folds(vararg items: Item) = conversation(*items, busy = true).any { it is TimelineRow.Worked }
        // Two messages sent one after the other may both have joined it.
        assertFalse(folds(*work, user("See this"), user("And the docs")))
        assertFalse(folds(*work, user("See this"), user("And the docs"), run("b")))
        assertTrue(folds(*work, user("See this"), run("b"), user("And the docs")))
        val stop = Item(id(), Role.System, ItemBody.Delivery(DeliveryKind.Notice, summary = "You stopped this turn"))
        val other = Item(id(), Role.System, ItemBody.Delivery(DeliveryKind.Notice, summary = "Compacted"))
        assertTrue(folds(*work, stop, user("Again")))
        assertTrue(folds(*work, stop, other, user("Again")))
        assertFalse(folds(*work, other, user("Again")))
        // Folded while the agent was idle, it stays so when something sets the agent to work again.
        val shown = WorkShown()
        fun after(busy: Boolean) = shown.timeline(rows(*work, user("Again")), ConversationState(busy = busy), emptyMap(), reading = false)
        assertFalse(after(busy = true).any { it is TimelineRow.Worked })
        assertTrue(after(busy = false).any { it is TimelineRow.Worked })
        assertTrue(after(busy = true).any { it is TimelineRow.Worked })
    }

    @Test
    fun workWaitsForTheHelpersItLaunchedAndCountsOnesThatFailed() {
        val launch = tool("Agent")
        val items = arrayOf(user("Fix it"), launch, run("a"), sent("Hi"), said("It is on the way."), user("Thanks"))
        fun line(status: ToolStatus, id: String = launch.id) =
            conversationTimeline(rows(*items), ConversationState(subagents = listOf(Subagent(id, status = status)))).filterIsInstance<TimelineRow.Worked>().singleOrNull()
        assertEquals(null, line(ToolStatus.Running))
        assertEquals(null, line(ToolStatus.Waiting))
        assertEquals(StepGlyph.Succeeded, line(ToolStatus.Succeeded)?.glyph)
        assertEquals(StepGlyph.PartlyFailed, line(ToolStatus.Failed)?.glyph)
        assertTrue(line(ToolStatus.Failed)!!.summary.endsWith(" · 1 failed"))
        // Opened, and before it folds, the step that launched it is the one that failed.
        fun launched(vararg items: Item, launch: ToolStatus = ToolStatus.Succeeded): ToolStatus? {
            val step = tool("Agent", launch)
            val state = ConversationState(subagents = listOf(Subagent(step.id, status = ToolStatus.Failed)))
            return stepStatus((conversationTimeline(rows(user("Fix it"), step, *items), state)[1] as TimelineRow.Step).item.body)
        }
        assertEquals(ToolStatus.Failed, launched(said("It is on the way.")))
        assertEquals(ToolStatus.Denied, launched(launch = ToolStatus.Denied))
        assertEquals(ToolStatus.Running, launched(launch = ToolStatus.Running))
        // Another exchange's doesn't hold it open.
        assertEquals(StepGlyph.Succeeded, line(ToolStatus.Running, id = "other")?.glyph)
    }

    @Test
    fun loadingEarlierMessagesLeavesWhatIsBeingReadOpen() {
        val ask = user("Fix it")
        val rest = arrayOf(said("Looking."), run("a"), run("b"), said("Fixed."), user("Thanks"))
        val earlier = arrayOf(user("Hello"), said("Hi."), run("c"), run("d"), said("Ready."))
        val shown = WorkShown()
        fun lines(work: WorkShown, vararg items: Item) =
            work.timeline(rows(*items), ConversationState(), emptyMap(), reading = true).filterIsInstance<TimelineRow.Worked>().map { it.open }
        assertEquals(emptyList(), lines(shown, *rest))
        assertEquals(listOf(false, true), lines(shown, *earlier, ask, *rest))
        // Coming back to the chat finds it as it was, even if its messages load after the screen shows.
        val back = WorkShown(shown.opened)
        assertEquals(emptyList(), lines(back))
        assertEquals(listOf(false, true), lines(back, *earlier, ask, *rest))
    }

    @Test
    fun workThatShowsAgainIsKeptOpenWhenItFoldsWhileBeingRead() {
        val going = arrayOf(user("Fix it"), said("Looking."), run("a"), run("b"), said("Fixed."))
        val resumed = arrayOf(*going, run("c", ToolStatus.Running))
        val shown = WorkShown()
        fun line(reading: Boolean, vararg items: Item) =
            shown.timeline(rows(*items, user("Thanks")), ConversationState(), emptyMap(), reading).filterIsInstance<TimelineRow.Worked>().singleOrNull()?.open
        assertEquals(false, line(reading = false, *going))
        assertEquals(null, line(reading = true, *resumed))
        assertEquals(true, line(reading = true, *going))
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
