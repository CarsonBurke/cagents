package dev.cagents.mobile

import dev.cagents.mobile.client.Decision
import dev.cagents.mobile.protocol.AccountState
import dev.cagents.mobile.protocol.AccountUsageState
import dev.cagents.mobile.protocol.Activity
import dev.cagents.mobile.protocol.AgentOwner
import dev.cagents.mobile.protocol.AgentStanding
import dev.cagents.mobile.protocol.Allowance
import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.Catalog
import dev.cagents.mobile.protocol.ChangeKind
import dev.cagents.mobile.protocol.Check
import dev.cagents.mobile.protocol.CheckCounts
import dev.cagents.mobile.protocol.CheckState
import dev.cagents.mobile.protocol.CommandAction
import dev.cagents.mobile.protocol.CommitOffer
import dev.cagents.mobile.protocol.DeliveryKind
import dev.cagents.mobile.protocol.DetailKind
import dev.cagents.mobile.protocol.ErrorCode
import dev.cagents.mobile.protocol.Event
import dev.cagents.mobile.protocol.FastModeState
import dev.cagents.mobile.protocol.Feature
import dev.cagents.mobile.protocol.FieldAnswer
import dev.cagents.mobile.protocol.FirstStaged
import dev.cagents.mobile.protocol.ImageAttachment
import dev.cagents.mobile.protocol.ItemBody
import dev.cagents.mobile.protocol.LimitWait
import dev.cagents.mobile.protocol.LimitWaitChange
import dev.cagents.mobile.protocol.LimitWaitState
import dev.cagents.mobile.protocol.MergeOffer
import dev.cagents.mobile.protocol.MergeWords
import dev.cagents.mobile.protocol.ModelChoice
import dev.cagents.mobile.protocol.NextStep
import dev.cagents.mobile.protocol.NextStepGroup
import dev.cagents.mobile.protocol.NoticeKind
import dev.cagents.mobile.protocol.PlanStatus
import dev.cagents.mobile.protocol.PullRequestOffer
import dev.cagents.mobile.protocol.PullRequestState
import dev.cagents.mobile.protocol.QueueTiming
import dev.cagents.mobile.protocol.RequestKind
import dev.cagents.mobile.protocol.ReviewState
import dev.cagents.mobile.protocol.Role
import dev.cagents.mobile.protocol.RunState
import dev.cagents.mobile.protocol.MessageOutcome
import dev.cagents.mobile.protocol.SendMode
import dev.cagents.mobile.protocol.SendNow
import dev.cagents.mobile.protocol.SentBack
import dev.cagents.mobile.protocol.ServerLine
import dev.cagents.mobile.protocol.SessionLimit
import dev.cagents.mobile.protocol.Skill
import dev.cagents.mobile.protocol.SlashCommand
import dev.cagents.mobile.protocol.StartAccount
import dev.cagents.mobile.protocol.StepTally
import dev.cagents.mobile.protocol.StewardState
import dev.cagents.mobile.protocol.Stewarding
import dev.cagents.mobile.protocol.StepTitle
import dev.cagents.mobile.protocol.Surface
import dev.cagents.mobile.protocol.TerminalHistory
import dev.cagents.mobile.protocol.ToolStatus
import dev.cagents.mobile.protocol.TurnEnd
import dev.cagents.mobile.protocol.TurnOutcome
import dev.cagents.mobile.protocol.Unsearched
import dev.cagents.mobile.protocol.UsageWindow
import dev.cagents.mobile.protocol.WaitingFor
import dev.cagents.mobile.protocol.WorkChanges
import dev.cagents.mobile.protocol.WorkDone
import dev.cagents.mobile.protocol.WorkNext
import dev.cagents.mobile.protocol.WorkSize
import dev.cagents.mobile.protocol.decodeServerLine
import dev.cagents.mobile.protocol.encodeHello
import dev.cagents.mobile.protocol.encodeRequest
import java.io.File
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertIs
import kotlin.test.assertNotNull
import kotlin.test.assertNull
import kotlin.test.assertTrue
import kotlin.test.fail
import kotlinx.serialization.SerialName
import kotlinx.serialization.Serializable
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import kotlinx.serialization.json.long

/**
 * Holds the app to crates/mobile-api/fixtures/v1.jsonl, the bridge's
 * recording of every message API version 1 has had: each server message must
 * decode to what it says, and each client message the app sends must encode
 * exactly as recorded.
 */
class RecordedMessagesTest {
    private data class Recording(val name: String, val direction: String, val message: JsonObject)

    private val recordings: List<Recording> by lazy {
        val path = System.getProperty("cagents.mobileApiFixture")
            ?: fail("Run through Gradle, which points cagents.mobileApiFixture at the recording")
        File(path).readLines().filter { it.isNotBlank() }.map { line ->
            val obj = Json.parseToJsonElement(line).jsonObject
            Recording(
                name = obj["name"]!!.jsonPrimitive.content,
                direction = obj["direction"]!!.jsonPrimitive.content,
                message = obj["message"]!!.jsonObject,
            )
        }
    }

    private fun server(name: String): ServerLine {
        val recording = recordings.singleOrNull { it.name == name && it.direction == "server" }
            ?: fail("no server recording named '$name'")
        return decodeServerLine(recording.message.toString())
    }

    private inline fun <reified T : Event> event(name: String): T =
        assertIs<T>(assertIs<ServerLine.EventLine>(server(name)).event)

    @Test
    fun everyServerMessageDecodesToAKnownShape() {
        val servers = recordings.filter { it.direction == "server" }
        assertTrue(servers.isNotEmpty())
        for (recording in servers) {
            val decoded = decodeServerLine(recording.message.toString())
            assertTrue(decoded !is ServerLine.Unknown, "${recording.name} decoded as an unknown message")
            if (decoded is ServerLine.EventLine) {
                assertTrue(decoded.event !is Event.Unknown, "${recording.name} decoded as an unknown event")
            }
        }
    }

    @Test
    fun handshakeAndAnswers() {
        val welcome = assertIs<ServerLine.WelcomeLine>(server("welcome")).welcome
        assertEquals(1, welcome.api)
        assertEquals("0.1.3", welcome.serverVersion)
        assertEquals("desktop", welcome.host)

        assertEquals(ServerLine.Ok(7), server("ok"))

        val error = assertIs<ServerLine.Error>(server("error"))
        assertEquals(8, error.id)
        assertEquals(ErrorCode.NotWatching, error.error.code)
        assertEquals("Open the conversation before acting on it.", error.error.message)

        val refusal = assertIs<ServerLine.Error>(server("error without id"))
        assertNull(refusal.id)
        assertEquals(ErrorCode.UnsupportedApi, refusal.error.code)
    }

    @Test
    fun sessions() {
        val session = event<Event.Sessions>("event sessions").sessions.single()
        assertEquals("8d4f2a8e-3c55-4b8e-9d2a-1f0c6b7e5a10", session.id)
        assertEquals(Surface.Chat, session.surface)
        assertEquals(Activity.Working, session.activity)
        assertEquals("Codex", session.providerLabel)
        assertEquals("Fix the build", session.title)
        assertEquals("cagents", session.project)
        assertEquals("Usage limit reached", session.failure)
        assertEquals(1700000000000, session.activeAt)
        assertTrue(session.watchable)
        assertFalse(session.terminalWatchable)
        val agent = assertNotNull(session.agent)
        assertEquals(AgentOwner.Session, agent.owner)
        assertEquals(RunState.Running, agent.run)
        assertEquals(session.lineage, agent.ownerLineage)
    }

    @Test
    fun agentsSayWhatTheyAreReallyDoing() {
        val limited = event<Event.Sessions>("event sessions with an agent out of usage").sessions.single()
        assertEquals(Activity.Working, limited.activity)
        assertEquals(AgentStanding.Limited, limited.standing)
        val stopping = event<Event.Conversation>("event conversation stopping").update.state
        assertTrue(stopping.busy)
        assertEquals(AgentStanding.Stopping, stopping.standing)
        // An older computer says nothing of it.
        assertNull(event<Event.Sessions>("event sessions").sessions.single().standing)
        assertNull(event<Event.Conversation>("event conversation").update.state.standing)
    }

    @Test
    fun sessionsSayWhereTheyAreInTheSidebarsOrder() {
        assertTrue(assertIs<ServerLine.WelcomeLine>(server("welcome sidebar")).welcome.supports(Feature.Sidebar))
        assertFalse(assertIs<ServerLine.WelcomeLine>(server("welcome features")).welcome.supports(Feature.Sidebar))
        assertNull(event<Event.Sessions>("event sessions").projects)
        val event = event<Event.Sessions>("event sessions in channels")
        val session = event.sessions.single()
        val project = assertNotNull(event.projects).single()
        assertEquals(project.id, session.projectId)
        assertEquals("cagents", project.name)
        assertEquals(listOf("Migration", ""), project.channels.map { it.title })
        assertEquals(project.channels.first().id, session.channel)
        assertEquals("fix/migration", project.channels.first().worktree)
        assertNull(project.channels.last().worktree)
        assertEquals("fix/migration", session.worktree)
        assertEquals(Activity.Waiting, session.activity)
        assertEquals(WaitingFor.Approval, session.waitingFor)
    }

    @Test
    fun waitingSessionsSayWhatTheyAsk() {
        assertTrue(
            assertIs<ServerLine.WelcomeLine>(server("welcome request summaries")).welcome.supports(Feature.RequestSummaries),
        )
        assertFalse(assertIs<ServerLine.WelcomeLine>(server("welcome sidebar")).welcome.supports(Feature.RequestSummaries))
        assertNull(event<Event.Sessions>("event sessions in channels").sessions.single().request)
        val (approval, question) = event<Event.Sessions>("event sessions with request summaries").sessions
        assertEquals(RequestKind.Approval, approval.request?.kind)
        assertEquals("Bash: rm -rf target/snapshots && cargo test", approval.request?.summary)
        assertEquals(RequestKind.Question, question.request?.kind)
        assertEquals("Which registry should I publish to? (+1 more)", question.request?.summary)
        val saved = event<Event.Sessions>("event sessions with a saved request").sessions.single()
        assertEquals("Decide on your computer: Save the command “Release notes”", saved.savedRequest)
        assertNull(saved.request)
    }

    @Test
    fun terminalWatchesHaveTheirOwnCapabilityAndEvents() {
        val terminal = event<Event.Sessions>("event terminal session").sessions.single()
        assertEquals(Surface.Terminal, terminal.surface)
        assertFalse(terminal.watchable)
        assertTrue(terminal.terminalWatchable)

        val screen = event<Event.TerminalScreenUpdated>("event terminal_screen").screen
        assertEquals(terminal.id, screen.session)
        assertEquals(Activity.Working, screen.activity)
        assertEquals(1700000000000L, screen.lastOutputAt)
        assertEquals(80, screen.columns)
        assertEquals(2, screen.rows)
        assertEquals(listOf("Running tests", "  3 passed"), screen.lines)
        assertFalse(screen.clipped)

        assertFalse(screen.earlier)
        assertTrue(event<Event.TerminalScreenUpdated>("event terminal_screen with rows above it").screen.earlier)
        assertEquals(
            TerminalHistory(80, listOf("Running tests", ""), above = "412-80-8-9f86d081884c7d65"),
            assertIs<ServerLine.Ok>(server("ok terminal history")).history,
        )

        val ending = event<Event.TerminalWatchEnded>("event terminal_ended").ending
        assertEquals(terminal.id, ending.session)
        assertEquals("The terminal is no longer running this agent.", ending.message)
    }

    @Test
    fun aSessionSaysWhatItLeftRunning() {
        val session = event<Event.Sessions>("event sessions with a command left running").sessions.single()
        assertEquals("Waiting for a background command: cargo build", session.background)
    }

    @Test
    fun savedConversationsSayWhereEachIsOpenOrWhyItCantGoOn() {
        val saved = assertNotNull(assertIs<ServerLine.Ok>(server("ok saved conversations")).saved)
        assertTrue(saved.more && saved.reading)
        assertNull(saved.unsearched)
        val missing = assertNotNull(assertIs<ServerLine.Ok>(server("ok saved conversations while what was said is read")).saved)
        assertEquals(Unsearched.Reading, missing.unsearched)
        val (open, gone) = saved.conversations
        assertEquals("claude/system:f0e49307-af96-4edd-b23f-60b185fe4fea", open.id)
        assertEquals("8d4f2a8e-3c55-4b8e-9d2a-1f0c6b7e5a10", open.session)
        assertEquals("fix/totals", open.worktree)
        assertEquals("…the invoice rounding differs by a cent", open.passage)
        assertNull(open.unavailable)
        assertEquals("Opus 5.6", open.model)
        assertNull(gone.model)
        assertNull(gone.session)
        assertEquals("Its folder no longer exists. Restore the folder to resume it.", gone.unavailable)
        val failed = assertIs<ServerLine.Error>(server("error history.resume start failed"))
        assertEquals(ErrorCode.StartFailed, failed.error.code)
        assertTrue(assertIs<ServerLine.WelcomeLine>(server("welcome history")).welcome.supports(Feature.History))
    }

    @Test
    fun aComputerSaysWhetherANewChatTakesFiles() {
        assertTrue(assertIs<ServerLine.WelcomeLine>(server("welcome start attachments")).welcome.supports(Feature.StartAttachments))
        assertFalse(assertIs<ServerLine.WelcomeLine>(server("welcome history")).welcome.supports(Feature.StartAttachments))
    }

    @Test
    fun aComputerSaysWhatANewChatCanBeginWith() {
        assertTrue(assertIs<ServerLine.WelcomeLine>(server("welcome start commands")).welcome.supports(Feature.StartCommands))
        assertFalse(assertIs<ServerLine.WelcomeLine>(server("welcome start attachments")).welcome.supports(Feature.StartCommands))
        assertEquals(
            Catalog(
                commands = listOf(SlashCommand("context", "Show current context usage")),
                skills = listOf(Skill("release", "Cut a release", "/release")),
            ),
            assertIs<ServerLine.Ok>(server("ok work commands")).catalog,
        )
        assertEquals(Catalog(), assertIs<ServerLine.Ok>(server("ok work commands where there are none")).catalog)
    }

    @Test
    fun accountsSayWhatEachHasLeftAndLimitedSessionsWhenTheyGoOn() {
        val welcome = assertIs<ServerLine.WelcomeLine>(server("welcome usage")).welcome
        assertTrue(welcome.supports(Feature.Usage) && welcome.supports(Feature.LimitWaits))
        val accounts = assertNotNull(assertIs<ServerLine.Ok>(server("ok accounts")).accounts)
        assertEquals(1_700_000_000_000, accounts.readAt)
        val (claude, muse) = accounts.providers
        val (work, other) = claude.accounts
        assertEquals("Max 20x", work.plan)
        assertTrue(work.default && work.stale)
        assertEquals(AccountState.Limited, work.state)
        assertEquals(1_700_009_000_000, work.backAt)
        assertEquals(UsageWindow("5-hour", 0, resetsAt = 1_700_009_000_000), work.windows.first())
        assertTrue(work.windows.last().refilled)
        assertEquals(AccountState.SignedOut, other.state)
        assertTrue(muse.automatic && muse.unreported)
        assertEquals("Muse didn't answer in time", muse.accounts.single().detail)
        // From a computer that doesn't take a choice of the default.
        assertNull(accounts.revision)
        assertNull(work.id)

        assertNull(welcome.now)
        assertEquals(1_700_000_000_000, assertIs<ServerLine.WelcomeLine>(server("welcome with its clock")).welcome.now)
        assertTrue(assertIs<ServerLine.WelcomeLine>(server("welcome account default")).welcome.supports(Feature.AccountDefault))
        val chosen = assertNotNull(assertIs<ServerLine.Ok>(server("ok accounts with a default chosen")).accounts)
        assertEquals(13L, chosen.revision)
        val codex = chosen.providers.single()
        assertTrue(codex.shells && codex.accounts.single().default)
        assertEquals("codex/6a0d4c2e-9b1f-4e57-8c3a-7d2e1f0b9a46", codex.accounts.single().id)
        // From a computer that doesn't say who is signed in.
        assertNull(codex.accounts.single().login)
        val signedIn = assertNotNull(assertIs<ServerLine.Ok>(server("ok accounts with a login")).accounts)
        assertEquals("3f9a1c0be27d45688c1d0e5f7a2b9364", signedIn.providers.single().accounts.single().login)

        assertEquals(
            LimitWait(LimitWaitState.Ended, until = 1_700_009_000_000, account = "Work"),
            assertIs<ServerLine.Ok>(server("ok limit")).limit,
        )
        assertEquals(
            LimitWait(LimitWaitState.Overdue, until = 1_699_900_000_000, back = true, own = true),
            assertIs<ServerLine.Ok>(server("ok limit of its own account")).limit,
        )
        assertEquals(
            LimitWait(LimitWaitState.Waiting, allOut = true),
            assertIs<ServerLine.Ok>(server("ok limit of every account")).limit,
        )
        assertEquals(
            SessionLimit(resetsAt = 1_700_009_000_000, reset = "3am (UTC)"),
            event<Event.Sessions>("event sessions out of usage").sessions.single().limit,
        )
        assertEquals(
            SessionLimit(resetsAt = 1_700_009_000_000, goesOn = true),
            event<Event.Sessions>("event sessions waiting for usage").sessions.single().limit,
        )
    }

    @Test
    fun notifications() {
        val notice = event<Event.Notifications>("event notifications").notices.single()
        assertEquals(NoticeKind.Waiting, notice.kind)
        assertEquals(RequestKind.Approval, notice.request)
        assertEquals("Agent needs your attention", notice.title)
        assertEquals("Run cargo test?", notice.preview)
        assertEquals("Fix the build", notice.conversation)
    }

    @Test
    fun notificationsCarryTheDaemonsAsksClassification() {
        val notices = event<Event.Notifications>("event notifications asks").notices
        assertEquals(listOf(true, false), notices.map { it.asks })
    }

    @Test
    fun conversationResetWithStateAndAppends() {
        val update = event<Event.Conversation>("event conversation").update
        assertTrue(update.reset)
        assertEquals(listOf("i1", "i2"), update.order)

        val text = update.items[0]
        assertEquals(Role.User, text.role)
        assertEquals(ItemBody.Text("Fix the build", thinking = false, commentary = false), text.body)
        assertEquals(1L, text.startedAt)
        assertEquals(2L, text.at)

        val command = assertIs<ItemBody.Command>(update.items[1].body)
        assertEquals(CommandAction.Run, command.action)
        assertEquals(ToolStatus.Failed, command.status)
        assertEquals(101, command.exitCode)
        assertEquals(5000L, command.durationMs)
        assertEquals("the tests", command.label)
        assertTrue(command.clipped)

        val append = update.appends.single()
        assertEquals("i3", append.id)
        assertEquals(12L, append.offset)
        assertEquals(" more", append.text)
        assertEquals(3L, append.at)

        val state = update.state
        assertEquals(Activity.Waiting, state.activity)
        assertTrue(state.busy && state.ready && state.hasEarlier)
        assertEquals("Usage limit reached", state.error)
        assertEquals("Saved history", state.readOnly)
        assertEquals("opus", state.model)
        assertEquals(PlanStatus.Active, state.plan.single().status)
        assertEquals("Also run clippy", state.queued.single().text)
        assertFalse(state.queued.single().withAgent)
        assertNull(state.queued.single().timing)
        val withAgent = event<Event.Conversation>("event conversation with agent").update.state.queued.single()
        assertEquals("Only the unit tests", withAgent.text)
        assertTrue(withAgent.withAgent)
        val steer = event<Event.Conversation>("event conversation next step").update.state.queued.single()
        assertEquals("Start with checkout.", steer.text)
        assertEquals(QueueTiming.NextStep, steer.timing)
        assertFalse(steer.withAgent)
        assertEquals(ToolStatus.Running, state.subagents.single().status)

        val request = state.requests.single()
        assertEquals(RequestKind.Approval, request.kind)
        assertEquals("Run cargo test?", request.title)
        assertEquals(listOf("allow", "deny"), request.actions.map { it.id })
        val field = request.fields.single()
        assertEquals("reason", field.id)
        assertEquals(listOf("ci"), field.choices.map { it.id })
    }

    @Test
    fun everyItemKind() {
        val bodies = event<Event.Conversation>("item changes").update.items.associate { it.id to it.body }

        val changes = assertIs<ItemBody.Changes>(bodies["c"])
        val file = changes.files.single()
        assertEquals(ChangeKind.Renamed, file.change)
        assertEquals("src/old.rs", file.from)
        assertEquals(3L, file.addedLines)
        assertEquals(1L, file.removedLines)

        val search = assertIs<ItemBody.WebSearch>(bodies["w"])
        assertEquals("serde flatten", search.query)
        assertEquals("https://serde.rs", search.results.single().url)

        val tool = assertIs<ItemBody.Tool>(bodies["t"])
        assertEquals("mcp__search", tool.name)
        assertEquals(ToolStatus.Waiting, tool.status)

        assertEquals(ItemBody.Image("A screenshot"), bodies["m"])

        val delivery = assertIs<ItemBody.Delivery>(bodies["d"])
        assertEquals(DeliveryKind.Report, delivery.delivery)
        assertEquals("Explore", delivery.from)
        assertEquals("Found it", delivery.body)
    }

    @Test
    fun stepsArriveNamedAsTheDesktopNamesThem() {
        assertTrue(assertIs<ServerLine.WelcomeLine>(server("welcome step titles")).welcome.supports(Feature.StepTitles))
        assertFalse(assertIs<ServerLine.WelcomeLine>(server("welcome start work")).welcome.supports(Feature.StepTitles))

        val update = event<Event.Conversation>("event conversation step titles").update
        val items = update.items.associateBy { it.id }
        assertEquals(StepTitle("Read", "src/report.rs", path = true, tally = StepTally.Read), items["read"]?.step)
        assertEquals(StepTitle("Searched", "for invoice in src", tally = StepTally.Search), items["search"]?.step)
        assertEquals(StepTitle("Edited", "2 files", tally = StepTally.Edit, count = 2), items["edit"]?.step)
        assertEquals(StepTitle("Updated the plan", "1 of 3 done", tally = StepTally.Tool), items["plan"]?.step)
        assertEquals(StepTally.Web, items["web"]?.step?.tally)
        assertEquals(StepTitle("Viewed", "A screenshot", tally = StepTally.Image), items["image"]?.step)

        val files = assertIs<ItemBody.Changes>(items["edit"]?.body).files
        assertEquals(
            listOf("-let total = 0;", "+let total = sum(lines);", "", "+const RETRIES: u32 = 3;"),
            files.first().preview,
        )
        assertEquals(listOf("+pub mod report;"), files.last().preview)

        assertEquals(TurnEnd(TurnOutcome.FinishedWithError, 1700000000000), update.state.finished)

        // A computer without the feature sends none of it.
        val plain = event<Event.Conversation>("item changes").update
        assertTrue(plain.items.all { it.step == null })
        assertTrue(assertIs<ItemBody.Changes>(plain.items.first { it.id == "c" }.body).files.single().preview.isEmpty())
        assertNull(plain.state.finished)
        assertNull(plain.state.lastActive)

        val reopened = event<Event.Conversation>("event conversation last active").update
        assertNull(reopened.state.finished)
        assertEquals(1700000000000L, reopened.state.lastActive)
    }

    @Test
    fun unknownStepTalliesAndOutcomesStillDecode() {
        val line = """{"type":"event","event":"conversation","data":{"session":"s","reset":false,""" +
            """"state":{"activity":"idle","busy":false,"ready":true,"exited":false,"has_earlier":false,"loading_earlier":false,""" +
            """"finished":{"outcome":"vanished","at":5}},""" +
            """"items":[{"id":"x","role":"assistant","kind":"tool","name":"n","step":{"verb":"Did","tally":"teleport"}}]}}"""
        val update = assertIs<Event.Conversation>(assertIs<ServerLine.EventLine>(decodeServerLine(line)).event).update
        assertEquals(StepTitle("Did", tally = StepTally.Unknown), update.items.single().step)
        assertEquals(TurnEnd(TurnOutcome.Unknown, 5), update.state.finished)

        val unreadable = line.replace("""{"verb":"Did","tally":"teleport"}""", """{"verb":7,"count":"many"}""")
        val item = assertIs<Event.Conversation>(assertIs<ServerLine.EventLine>(decodeServerLine(unreadable)).event).update.items.single()
        assertEquals("n", assertIs<ItemBody.Tool>(item.body).name)
        assertNull(item.step)
    }

    @Test
    fun featuresDecodeAndAnInstalledAppStillReadsDetails() {
        val welcome = assertIs<ServerLine.WelcomeLine>(server("welcome features")).welcome
        assertEquals(setOf("conversation_details"), welcome.features)
        assertTrue(welcome.supports(Feature.ConversationDetails))
        // An app from before features knew only the flag, and ignores the list.
        val recording = recordings.single { it.name == "welcome features" }
        val installed = LenientJson.decodeFromJsonElement(InstalledWelcome.serializer(), recording.message)
        assertTrue(installed.conversationDetails)
        val old = assertIs<ServerLine.WelcomeLine>(server("welcome")).welcome
        assertEquals(emptySet(), old.features)
        assertFalse(old.supports(Feature.ConversationDetails))
    }

    @Test
    fun aQuestionSaysWhichFieldsTakeATypedAnswer() {
        val welcome = assertIs<ServerLine.WelcomeLine>(server("welcome decision features")).welcome
        assertTrue(welcome.supports(Feature.TypedAnswers))
        assertFalse(assertIs<ServerLine.WelcomeLine>(server("welcome features")).welcome.supports(Feature.TypedAnswers))
        val update = event<Event.Conversation>("event conversation question").update
        val fields = update.state.requests.single().fields
        assertEquals(listOf(false, true), fields.map { it.choicesOnly })
        assertEquals(listOf(false, true), fields.map { it.multiple })
        assertEquals("From this morning", fields.first().choices.first().description)
    }

    @Test
    fun denyingAnApprovalCanCarryANoteToTheAgent() {
        val welcome = assertIs<ServerLine.WelcomeLine>(server("welcome decision features")).welcome
        assertTrue(welcome.supports(Feature.ActionNotes))
        assertFalse(assertIs<ServerLine.WelcomeLine>(server("welcome features")).welcome.supports(Feature.ActionNotes))
        val actions = event<Event.Conversation>("event conversation approval").update.state.requests.single().actions
        assertEquals(listOf("deny"), actions.filter { it.note }.map { it.id })
        assertEquals("Allows Bash(make db-reset) until this session ends.", actions[1].description)
    }

    @Test
    fun theComposerLearnsWhatTheConversationOffers() {
        val welcome = assertIs<ServerLine.WelcomeLine>(server("welcome composer features")).welcome
        listOf(Feature.QueueControl, Feature.ChatSettings, Feature.SlashCommands).forEach {
            assertTrue(welcome.supports(it), it.name)
            assertFalse(assertIs<ServerLine.WelcomeLine>(server("welcome decision features")).welcome.supports(it))
        }
        val update = event<Event.Conversation>("event conversation composer").update
        val controls = assertNotNull(update.state.controls)
        assertTrue(controls.steer && controls.queue && controls.removeQueued && controls.sendQueuedNow && controls.compact)
        assertEquals(SendNow.Delivering, update.state.sendNow)
        assertEquals("high", update.state.reasoning)
        assertEquals("default", update.state.permissionMode)
        assertEquals(FastModeState.Off, update.state.fastMode?.state)
        assertEquals("Fast mode is disabled by the organization.", update.state.fastMode?.disabledReason)
        val catalog = assertNotNull(update.catalog)
        assertEquals(listOf("low", "high"), catalog.models.single().reasoning)
        assertEquals("Ask before edits", catalog.permissionModes.single().label)
        assertEquals("review", catalog.commands.single().name)
        assertEquals("/release", catalog.skills.single().invocation)
        // A computer from before the composer features sends none of it.
        val old = event<Event.Conversation>("event conversation").update
        assertNull(old.state.controls)
        assertNull(old.catalog)
    }

    @Test
    fun aFeatureFromANewerComputerIsKeptButSupportsNothingKnown() {
        val line = """{"type":"welcome","api":1,"server_version":"9","features":["teleport"]}"""
        val welcome = assertIs<ServerLine.WelcomeLine>(decodeServerLine(line)).welcome
        assertEquals(setOf("teleport"), welcome.features)
        Feature.entries.forEach { assertFalse(welcome.supports(it)) }
    }

    @Test
    fun detailPagesKeepTheRequestIdAndPayload() {
        val old = assertIs<ServerLine.WelcomeLine>(server("welcome")).welcome
        assertEquals(false, old.conversationDetails)
        val current = assertIs<ServerLine.WelcomeLine>(server("welcome conversation details")).welcome
        assertTrue(current.conversationDetails)
        assertTrue(current.supports(Feature.ConversationDetails))
        val output = assertIs<ServerLine.Ok>(server("ok output page"))
        assertEquals(20L, output.id)
        assertEquals("Done\n", output.page?.text)
        assertEquals("next", output.page?.next)
        val diff = assertIs<ServerLine.Ok>(server("ok diff page"))
        assertEquals("-old\n+new\n", diff.page?.patches?.single()?.text)
        val image = assertIs<ServerLine.Ok>(server("ok image page"))
        assertEquals("aW1hZ2U=", image.page?.base64)
    }

    @Test
    fun anAnswerSaysWhatItsPicturesAre() {
        assertTrue(assertIs<ServerLine.WelcomeLine>(server("welcome pictures")).welcome.supports(Feature.Pictures))
        val (before, after) = event<Event.Conversation>("event conversation pictures").update.items.single().pictures
        assertEquals("/tmp/before.png", before.address)
        assertEquals(1080 to 2400, before.width to before.height)
        assertTrue(before.changed)
        assertNull(before.unavailable)
        assertEquals("This picture isn’t on the computer.", after.unavailable)
        assertEquals(0, after.width)
        assertTrue(event<Event.Conversation>("event conversation").update.items.all { it.pictures.isEmpty() })
    }

    @Test
    fun severalPhotosNeedTheirOwnFeature() {
        assertTrue(assertIs<ServerLine.WelcomeLine>(server("welcome multiple images")).welcome.supports(Feature.MultipleImages))
        assertFalse(assertIs<ServerLine.WelcomeLine>(server("welcome start work")).welcome.supports(Feature.MultipleImages))
    }

    @Test
    fun filesNeedTheirOwnFeature() {
        assertTrue(assertIs<ServerLine.WelcomeLine>(server("welcome attach files")).welcome.supports(Feature.AttachFiles))
        assertTrue(assertIs<ServerLine.WelcomeLine>(server("welcome resume uploads")).welcome.supports(Feature.ResumeUploads))
        assertEquals(6, assertIs<ServerLine.Ok>(server("ok received")).received)
        val keyed = assertIs<ServerLine.WelcomeLine>(server("welcome message keys")).welcome
        assertTrue(keyed.supports(Feature.MessageKeys))
        assertEquals("service", keyed.service)
        assertEquals(MessageOutcome.NotSent, assertIs<ServerLine.Ok>(server("ok message")).message)
        assertFalse(assertIs<ServerLine.WelcomeLine>(server("welcome multiple images")).welcome.supports(Feature.AttachFiles))
    }

    @Test
    fun startingWorkAnswersWithWhatItMade() {
        assertTrue(assertIs<ServerLine.WelcomeLine>(server("welcome start work")).welcome.supports(Feature.StartWork))
        assertFalse(assertIs<ServerLine.WelcomeLine>(server("welcome answer unwatched features")).welcome.supports(Feature.StartWork))

        val options = assertNotNull(assertIs<ServerLine.Ok>(server("ok work options")).start)
        assertEquals("claude", options.defaultProvider)
        assertTrue(options.canCreateWorktrees)
        assertEquals(listOf("feature/invoices"), options.worktrees)
        val (claude, omp) = options.providers
        assertEquals("Claude Code", claude.label)
        assertEquals(listOf(Surface.Chat, Surface.Terminal), claude.surfaces)
        assertEquals(listOf("manual", "acceptEdits"), claude.permissionModes.map { it.id })
        assertEquals("Allow file edits; review other tool requests", claude.permissionModes[1].description)
        assertEquals("acceptEdits", claude.defaultPermissionMode)
        assertEquals(emptyList(), omp.permissionModes)
        assertNull(omp.defaultPermissionMode)
        val none = assertNotNull(assertIs<ServerLine.Ok>(server("ok work options for a folder with no provider")).start)
        assertEquals(emptyList(), none.providers)
        assertNull(none.defaultProvider)
        assertFalse(none.canCreateWorktrees)

        assertEquals("fix/totals", assertIs<ServerLine.Ok>(server("ok worktree")).worktree)
        assertEquals("6a0d4c2e-9b1f-4e57-8c3a-7d2e1f0b9a44", assertIs<ServerLine.Ok>(server("ok channel")).channel)
        val started = assertIs<ServerLine.Ok>(server("ok session started"))
        assertEquals("0f5c9d1e-2a3b-4c5d-8e6f-7a8b9c0d1e2f", started.agent)
        assertNull(started.session)
        assertEquals(
            "8d4f2a8e-3c55-4b8e-9d2a-1f0c6b7e5a10",
            assertIs<ServerLine.Ok>(server("ok session started with its session")).session,
        )
        val unknown = assertIs<ServerLine.Error>(server("error session.start outcome unknown"))
        assertEquals(ErrorCode.OutcomeUnknown, unknown.error.code)

        // What the desktop would start on, sent back as shown.
        val remembered = assertNotNull(assertIs<ServerLine.Ok>(server("ok work options with the remembered model")).start).providers.single()
        assertEquals("gpt-5.5", remembered.model)
        assertEquals("high", remembered.reasoning)
        assertNull(claude.model)
        assertNull(claude.reasoning)
    }

    @Test
    fun startingWorkOffersModelsAndAccounts() {
        assertTrue(assertIs<ServerLine.WelcomeLine>(server("welcome start choices")).welcome.supports(Feature.StartChoices))
        assertFalse(assertIs<ServerLine.WelcomeLine>(server("welcome start work")).welcome.supports(Feature.StartChoices))
        val (codex, claude) = assertNotNull(assertIs<ServerLine.Ok>(server("ok work options with models and accounts")).start).providers
        assertEquals(ModelChoice("gpt-5.5", "GPT-5.5", listOf("low", "high"), "low"), codex.models[0])
        assertEquals("gpt-5.5", codex.defaultModel)
        assertEquals("codex/system" to null, codex.defaultAccount to codex.preferredAccount)
        assertEquals(null to "claude/system", claude.defaultAccount to claude.preferredAccount)
        val (personal, work) = codex.accounts
        assertEquals(StartAccount("codex/system", "Personal", "Pro", Allowance("Weekly", 57, 1700000000000)), personal)
        assertTrue(work.limited && work.signedOut)
        assertEquals(listOf("gpt-5.5-mini"), work.offer?.models?.map { it.id })
        val states = assertNotNull(assertIs<ServerLine.Ok>(server("ok work options with account usage states")).start)
            .providers.single().accounts
        assertEquals(
            listOf(AccountUsageState.Unread, AccountUsageState.Unavailable, AccountUsageState.Unreported),
            states.map { it.usageState },
        )
    }

    @Test
    fun startingWorkSaysWhatStandsInForWhatWasChosen() {
        val options = assertNotNull(assertIs<ServerLine.Ok>(server("ok work options in place of what was chosen")).start)
        assertEquals("Claude Code is signed out, so this chat starts on Codex.", options.defaultProviderReplaced)
        val offer = options.providers.single().offer
        assertEquals("Codex no longer offers gpt-5.2, so this chat uses its default.", offer.modelReplaced)
        assertTrue(offer.mustChoosePermissionMode)
        assertTrue(assertNotNull(offer.permissionModeReplaced).endsWith("Choose its permissions to start."))
    }

    @Test
    fun aPhonePairedBeforeStartingWorkIsToldToPairAgain() {
        val withheld = assertIs<ServerLine.WelcomeLine>(server("welcome start work withheld")).welcome
        assertFalse(withheld.supports(Feature.StartWork))
        assertTrue(withheld.withholds(Feature.StartWork))
        assertFalse(assertIs<ServerLine.WelcomeLine>(server("welcome start work")).welcome.withholds(Feature.StartWork))
        assertFalse(assertIs<ServerLine.WelcomeLine>(server("welcome")).welcome.withholds(Feature.StartWork))
        val refused = assertIs<ServerLine.Error>(server("error start work not allowed"))
        assertEquals(ErrorCode.NotAllowed, refused.error.code)
        // Something withheld by a newer computer is kept, and withholds nothing known.
        val newer = """{"type":"welcome","api":1,"server_version":"9","withheld":["teleport"]}"""
        val later = assertIs<ServerLine.WelcomeLine>(decodeServerLine(newer)).welcome
        assertEquals(setOf("teleport"), later.withheld)
        Feature.entries.forEach { assertFalse(later.withholds(it)) }
    }

    @Test
    fun endings() {
        val ended = event<Event.ConversationEnded>("event conversation_ended")
        assertEquals("The conversation closed.", ended.message)
        assertEquals("The computer's cagents daemon is stopping.", event<Event.Closing>("event closing").message)
    }

    private val workRange = "a".repeat(40) + ".." + "b".repeat(40)

    @Test
    fun workInProgress() {
        assertTrue(assertIs<ServerLine.WelcomeLine>(server("welcome work")).welcome.supports(Feature.Work))
        assertFalse(assertIs<ServerLine.WelcomeLine>(server("welcome features")).welcome.supports(Feature.Work))

        val work = event<Event.WorkUpdated>("event work").work
        assertEquals(listOf("shop", "site"), work.projects.map { it.name })
        assertEquals(listOf(null, "Couldn't read its pull requests: no network"), work.projects.map { it.problem })
        val (totals, names) = work.items
        assertEquals(work.projects[0].id, totals.project)
        assertEquals("Total invoices by currency", totals.title)
        assertEquals("Invoices in two currencies no longer add up as one.", totals.summary)
        assertEquals("invoice-totals", totals.branch)
        assertEquals(WorkSize(addedLines = 14, removedLines = 3, files = 1), totals.size)
        assertEquals(1, totals.uncommitted)
        assertTrue(totals.unpushed)
        assertTrue(totals.stale)
        assertEquals(1700000040000, totals.touchedAt)
        assertEquals(listOf("8d4f2a8e-3c55-4b8e-9d2a-1f0c6b7e5a10"), totals.sessions)
        val draft = assertNotNull(totals.pullRequest)
        assertEquals(12, draft.number)
        assertEquals("https://github.com/acme/shop/pull/12", draft.url)
        assertEquals(PullRequestState.Open, draft.state)
        assertTrue(draft.draft)
        assertTrue(draft.conflicts)
        assertEquals(ReviewState.Required, draft.review)
        assertEquals(CheckCounts(passed = 3, failed = 1, pending = 2, cancelled = 1, skipped = 4), draft.checks)
        assertEquals(1700000041000, draft.updatedAt)
        assertNull(names.branch)
        assertNull(names.size)
        assertNull(names.touchedAt)
        assertEquals(ReviewState.Approved, names.pullRequest?.review)
        assertNull(names.pullRequest?.checks)
    }

    @Test
    fun whatAnItemSaysAndChanges() {
        val page = assertNotNull(assertIs<ServerLine.Ok>(server("ok pull request")).pullRequest)
        assertEquals("Total invoices by currency", page.title)
        assertEquals("Invoices in two currencies no longer add up as one.", page.body)
        assertEquals(PullRequestState.Open, page.state)
        assertTrue(page.draft)
        assertTrue(page.conflicts)
        assertEquals(ReviewState.ChangesRequested, page.review)
        assertEquals("ada", page.author)
        assertEquals("invoice-totals" to "main", page.head to page.base)
        assertEquals(workRange, page.range)
        assertEquals(
            listOf(
                Check("test", "CI", CheckState.Failed, "https://github.com/acme/shop/actions/runs/1"),
                Check("deploy", null, CheckState.Pending, null),
            ),
            page.checks,
        )
        val silent = assertNotNull(assertIs<ServerLine.Ok>(server("ok pull request with nothing to say")).pullRequest)
        assertEquals(PullRequestState.Merged, silent.state)
        assertEquals("", silent.body)
        assertNull(silent.range)

        val changes = assertNotNull(assertIs<ServerLine.Ok>(server("ok changes")).changes)
        assertEquals(workRange, changes.range)
        assertEquals("Total invoices by currency", changes.commits.single().subject)
        assertEquals("Adding them as one was wrong.", changes.commits.single().body)
        assertTrue(changes.moreCommits)
        val renamed = changes.files.single()
        assertEquals(ChangeKind.Renamed, renamed.change)
        assertEquals("src/sum.rs" to "src/totals.rs", renamed.from to renamed.path)
        assertEquals("notes.md", changes.uncommitted.single().path)
        assertEquals(40, changes.moreFiles)
        assertNull(changes.moreUncommitted)
        val many = assertNotNull(assertIs<ServerLine.Ok>(server("ok changes with more not committed")).changes)
        assertEquals(243 to 203, many.moreFiles to many.moreUncommitted)
        assertEquals(WorkChanges(), assertIs<ServerLine.Ok>(server("ok changes with none")).changes)

        val note = assertNotNull(assertIs<ServerLine.Ok>(server("ok page note")).page)
        assertEquals(DetailKind.Note, note.kind)
        assertEquals("This file isn't text.", note.text)
    }

    @Test
    fun whatCanBeDoneNext() {
        assertTrue(assertIs<ServerLine.WelcomeLine>(server("welcome publish withheld")).welcome.withholds(Feature.Publish))
        val sentBack = event<Event.WorkUpdated>("event work sent back").work.items.single().sentBack
        assertEquals(SentBack("Needs you: its agent is closed", needsYou = true), sentBack)
        val step = event<Event.WorkUpdated>("event work next step").work.items.single().nextStep
        assertEquals(NextStep(NextStepGroup.UnderWay, "Waits for a review"), step)

        val next = assertNotNull(assertIs<ServerLine.Ok>(server("ok work next")).next)
        val commit = assertNotNull(next.commit)
        assertEquals("invoice-totals", commit.branch)
        assertEquals("src/totals.rs", commit.files.single().path)
        assertEquals(2, commit.moreFiles)
        assertEquals("src/totals.rs", commit.staged.single().path)
        assertEquals(FirstStaged(commit.staged), commit.stagedAlone)
        val many = assertNotNull(assertIs<ServerLine.Ok>(server("ok work next with many staged")).next?.commit)
        assertEquals(1500, many.moreFiles)
        assertEquals(FirstStaged(commit.staged, moreFiles = 1200), many.stagedAlone)
        assertNull(CommitOffer("9d2a", files = commit.files).stagedAlone, "nothing is staged apart from the rest")
        val push = assertNotNull(next.push)
        assertEquals("Total invoices by currency", push.commits.single().subject)
        assertTrue(push.moreCommits && push.creates)
        assertNull(push.earlierCommits)
        assertEquals(12, assertIs<ServerLine.Ok>(server("ok work next with a long push")).next?.push?.earlierCommits)
        assertEquals(listOf("origin", "github.com/acme/shop", "invoice-totals"), listOf(push.remote, push.address, push.remoteBranch))
        assertEquals(
            PullRequestOffer("6b7e5a109d2a1f0c", "github.com/acme/shop", "main", "invoice-totals", "Total invoices by currency", "Adding them as one was wrong."),
            next.pullRequest,
        )
        assertEquals("The project has no remote to push to.", next.blocked)
        assertEquals(WorkNext(), assertIs<ServerLine.Ok>(server("ok work next with nothing")).next)

        val done = assertIs<ServerLine.Ok>(server("ok work done")).done
        assertEquals(WorkDone("Opened pull request #12.", "https://github.com/acme/shop/pull/12"), done)
    }

    @Test
    fun whatMergingWouldDo() {
        assertTrue(assertIs<ServerLine.WelcomeLine>(server("welcome merge withheld")).welcome.withholds(Feature.Merge))
        assertTrue(assertIs<ServerLine.WelcomeLine>(server("welcome merge")).welcome.supports(Feature.Merge))
        val offer = assertIs<ServerLine.Ok>(server("ok work merge question")).merge
        val words = MergeWords("Total invoices by currency (#12)", "Adding them as one was wrong.")
        val expected = MergeOffer(
            "9d2a1f0c6b7e5a10", 12, "Total invoices by currency", "acme/shop", "invoice-totals", "main", "b".repeat(40), "Squash and merge",
            words, listOf("Assisted-by: GPT-5"), listOf("1 check is still running: test"),
        )
        assertEquals(expected, offer)
        val held = assertNotNull(assertIs<ServerLine.Ok>(server("ok work merge question held")).merge)
        assertNull(held.seen)
        assertEquals("It's already merged.", held.held)
        assertTrue(held.again && held.merged)
    }

    @Test
    fun howWorkStandsInTheStewardQueue() {
        assertTrue(assertIs<ServerLine.WelcomeLine>(server("welcome steward")).welcome.supports(Feature.Steward))
        assertEquals(
            Stewarding(StewardState.Queued, "Steward: Queued 2", listOf("“Nightly” takes it when its turn comes"), canRemove = true),
            assertIs<ServerLine.Ok>(server("ok work stewarding")).stewarding,
        )
        assertEquals(Stewarding(canMark = true), assertIs<ServerLine.Ok>(server("ok work stewarding of one not in the queue")).stewarding)
    }

    @Test
    fun clientMessagesEncodeAsRecorded() {
        val session = "8d4f2a8e-3c55-4b8e-9d2a-1f0c6b7e5a10"
        val shop = "/home/person/shop/.git"
        val item = "5f0c6b7e5a108d4f2a8e3c554b8e9d2a"
        val calls: Map<String, Call> = mapOf(
            "ping" to Call.Ping,
            "sessions.watch" to Call.WatchSessions,
            "sessions.unwatch" to Call.UnwatchSessions,
            "notifications.watch" to Call.WatchNotifications,
            "notifications.unwatch" to Call.UnwatchNotifications,
            "notification.acknowledge" to Call.AcknowledgeNotification("0b0e7a52-6f6b-4f7c-8a35-5c9f3f0e2d11"),
            "work.next" to Call.ReadWorkNext(item),
            "work.commit" to Call.CommitWork(item, "9d2a1f0c6b7e5a10", "Total invoices by currency"),
            "work.commit of what is staged" to Call.CommitWork(item, "9d2a1f0c6b7e5a10", "Total invoices by currency", stagedOnly = true),
            "work.push" to Call.PushWork(item, "9d2a1f0c6b7e5a10"),
            "work.open_pull_request" to
                Call.OpenPullRequest(item, "9d2a1f0c6b7e5a10", "Total invoices by currency", "Adding them as one was wrong.", draft = true),
            "work.merge_question" to Call.AskMerge(item, shown = "a".repeat(40)),
            "work.merge" to Call.MergePullRequest(
                item, "9d2a1f0c6b7e5a10", MergeWords("Total invoices by currency (#12)", "Adding them as one was wrong."), anyway = true,
            ),
            "work.merge without a commit of its own" to Call.MergePullRequest(item, "9d2a1f0c6b7e5a10"),
            "work.stewarding" to Call.ReadStewarding(item),
            "work.steward" to Call.StewardWork(item),
            "work.unsteward" to Call.UnstewardWork(item),
            "conversation.watch" to Call.WatchConversation(session),
            "conversation.watch returning" to Call.WatchConversation(session, returning = true),
            "conversation.unwatch" to Call.UnwatchConversation(session),
            "terminal.watch" to Call.WatchTerminal(session),
            "terminal.unwatch" to Call.UnwatchTerminal(session),
            "terminal.history" to Call.ReadTerminalHistory(session),
            "terminal.history above" to Call.ReadTerminalHistory(session, above = "412-80-8-9f86d081884c7d65"),
            "history.search" to Call.SearchHistory("invoice rounding", "/work/shop/.git", from = 30),
            "history.search newest" to Call.SearchHistory(),
            "history.reopen" to Call.ReopenConversation(session),
            "history.resume" to Call.ResumeConversation(
                "claude/system:f0e49307-af96-4edd-b23f-60b185fe4fea", "Now round the shipping too.", "c3e9a1f4-5b7d-4e2a-9f80-1d6b3a5c7e95",
            ),
            "accounts.read" to Call.ReadAccounts,
            "accounts.set_default" to Call.SetDefaultAccount("codex", "codex/6a0d4c2e-9b1f-4e57-8c3a-7d2e1f0b9a46", 12),
            "accounts.set_default of a login" to Call.SetDefaultAccount("claude", "claude/system", 12, "3f9a1c0be27d45688c1d0e5f7a2b9364"),
            "accounts.set_default to automatic" to Call.SetDefaultAccount("codex", null, 12),
            "limit.read" to Call.ReadLimitWait(session),
            "limit.change" to Call.ChangeLimitWait(session, LimitWaitChange.Start),
            "conversation.read_checkpoint" to Call.RefreshReadCheckpoint(session),
            "conversation.read" to Call.ReadConversation(session, "1d79da8a-cd02-454c-a74e-411012875f33"),
            "conversation.load_earlier" to Call.LoadEarlier(session),
            "conversation.latest" to Call.ShowLatest(session),
            "conversation.latest following" to Call.ShowLatest(session, following = true),
            "conversation.send" to Call.Send(session, "Run the tests", SendMode.Steer),
            "conversation.output" to Call.ReadDetail(session, "c", DetailKind.Output),
            "conversation.diff" to Call.ReadDetail(session, "edit", DetailKind.Diff, "src/lib.rs", "next"),
            "conversation.image" to Call.ReadDetail(session, "image", DetailKind.Image),
            "conversation.image picture" to Call.ReadDetail(session, "answer", DetailKind.Image, picture = "3f1c9a7be0d24c58"),
            "conversation.send_image" to Call.SendImage(session, "Look here", SendMode.Send, ImageAttachment("image.png", "aW1hZ2U=")),
            "conversation.send_images" to Call.SendImages(
                session,
                "Which is right?",
                SendMode.Queue,
                listOf(ImageAttachment("before.png", "YmVmb3Jl"), ImageAttachment("after.png", "YWZ0ZXI=")),
            ),
            "file.stage" to Call.StageFile(
                "5b1c7d52-3f0e-4c1a-9a55-0d6f4b7f2f10", "build.log", 11,
                "7ba4c6a4bc4d2b0cb0b1f5b2a62ae0ff6b8e0f3ab8e1f3bb1c1e1c1b7e3f9a55", 6, "ZXJyb3I=",
            ),
            "conversation.send keyed" to
                Call.Send(session, "Run the tests", SendMode.Send, key = "0d5f5a63-52d1-4f6c-8f8e-6f3d3c0a7b11"),
            "message.outcome" to Call.MessageOutcome("0d5f5a63-52d1-4f6c-8f8e-6f3d3c0a7b11", "service"),
            "file.resume" to Call.ResumeFile(
                "5b1c7d52-3f0e-4c1a-9a55-0d6f4b7f2f10", "build.log", 11,
                "7ba4c6a4bc4d2b0cb0b1f5b2a62ae0ff6b8e0f3ab8e1f3bb1c1e1c1b7e3f9a55",
            ),
            "file.discard" to Call.DiscardFiles(listOf("5b1c7d52-3f0e-4c1a-9a55-0d6f4b7f2f10")),
            "conversation.send_files" to Call.SendFiles(
                session,
                "Why does the build fail?",
                SendMode.Queue,
                listOf(ImageAttachment("screen.png", "c2NyZWVu")),
                listOf("5b1c7d52-3f0e-4c1a-9a55-0d6f4b7f2f10"),
            ),
            "conversation.interrupt" to Call.Interrupt(session),
            "conversation.answer" to Call.Answer(session, "r1", "allow", listOf(FieldAnswer("reason", listOf("ci")))),
            "conversation.answer with note" to Call.Answer(session, "r2", "deny", emptyList(), note = "Use the staging database instead."),
            "request.answer" to Call.AnswerRequest("8d4f2a8e-3c55-4b8e-9d2a-1f0c6b7e5a10", "pR1q8cJm0kXz4Vb2nT7wYg", "allow"),
            "request.answer with choice and note" to Call.AnswerRequest(
                "8d4f2a8e-3c55-4b8e-9d2a-1f0c6b7e5a10", "pR1q8cJm0kXz4Vb2nT7wYg", "deny",
                listOf(FieldAnswer("registry", listOf("crates-io"))), note = "Wait until the changelog is merged.",
            ),
            "conversation.remove_queued" to Call.RemoveQueued(session, "q1"),
            "conversation.send_queued_now" to Call.SendQueuedNow(session),
            "conversation.set_model" to Call.SetModel(session, "opus", "high"),
            "conversation.set_permission_mode" to Call.SetPermissionMode(session, "plan"),
            "conversation.set_fast_mode" to Call.SetFastMode(session, true),
            "conversation.compact" to Call.Compact(session),
            "work.options" to Call.ReadWorkOptions(shop),
            "work.options in a worktree" to Call.ReadWorkOptions(shop, "feature/invoices"),
            "work.commands" to Call.ReadWorkCommands(shop, null, "claude"),
            "work.commands in a worktree on an account" to Call.ReadWorkCommands(
                shop, "feature/invoices", "codex", "codex/6a0d4c2e-9b1f-4e57-8c3a-7d2e1f0b9a46",
            ),
            "worktree.create" to Call.CreateWorktree(shop, "fix/totals"),
            "channel.create" to Call.CreateChannel(shop, "6a0d4c2e-9b1f-4e57-8c3a-7d2e1f0b9a44", "Fix the totals", "fix/totals"),
            "channel.create in the main checkout without a title" to Call.CreateChannel(shop, "6a0d4c2e-9b1f-4e57-8c3a-7d2e1f0b9a45"),
            "session.start" to Call.StartSession(
                "6a0d4c2e-9b1f-4e57-8c3a-7d2e1f0b9a44", Surface.Chat, "claude", "acceptEdits",
                "Fix the invoice totals.", "c3e9a1f4-5b7d-4e2a-9f80-1d6b3a5c7e92",
            ),
            "session.start in the default mode" to Call.StartSession(
                "6a0d4c2e-9b1f-4e57-8c3a-7d2e1f0b9a44", Surface.Terminal, "codex", null,
                "Run the tests.", "c3e9a1f4-5b7d-4e2a-9f80-1d6b3a5c7e93",
            ),
            "session.start with a model and reasoning" to Call.StartSession(
                "6a0d4c2e-9b1f-4e57-8c3a-7d2e1f0b9a44", Surface.Chat, "codex", "workspaceWrite",
                "Fix the invoice totals.", "c3e9a1f4-5b7d-4e2a-9f80-1d6b3a5c7e94",
                model = "gpt-5.5", reasoning = "high",
            ),
            "session.start on an account" to Call.StartSession(
                "6a0d4c2e-9b1f-4e57-8c3a-7d2e1f0b9a44", Surface.Chat, "codex", null,
                "Fix the invoice totals.", "c3e9a1f4-5b7d-4e2a-9f80-1d6b3a5c7e95",
                model = "gpt-5.5-mini", account = "codex/6a0d4c2e-9b1f-4e57-8c3a-7d2e1f0b9a46",
            ),
            "session.start_attached" to Call.StartAttached(
                "6a0d4c2e-9b1f-4e57-8c3a-7d2e1f0b9a44", "claude", "acceptEdits",
                "Why does the build fail?", "c3e9a1f4-5b7d-4e2a-9f80-1d6b3a5c7e96",
                listOf(ImageAttachment("screen.png", "c2NyZWVu")), listOf("5b1c7d52-3f0e-4c1a-9a55-0d6f4b7f2f10"),
            ),
            "work.watch" to Call.WatchWork,
            "work.unwatch" to Call.UnwatchWork,
            "work.pull_request" to Call.ReadPullRequest(item),
            "work.changes" to Call.ReadWorkChanges(item),
            "work.changes of a range" to Call.ReadWorkChanges(item, workRange),
            "work.file" to Call.ReadWorkFile(item, "src/totals.rs", "src/sum.rs", workRange, "9d2a1f0c6b7e5a10:65536"),
            "work.file uncommitted" to Call.ReadWorkFile(item, "src/totals.rs"),
            // The worked example in docs/mobile-api.md.
            "notifications.register" to Call.RegisterPush(
                "SHA256:lbmsoA0yIEcEiVDRnMWuzm+nV+3ZEEpVIURqFoeSspg",
                "https://fcm.googleapis.com/fcm/send/dSHQ9ZDV2wk:APA91bG",
                "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4",
                "BTBZMqHH6r4Tts7J_aSIgg",
                "AAAAC3NzaC1lZDI1NTE5AAAAQMrOBiS3PRPJJ3sOSSCu0l0DKHXiu955AiGXOe35oHowDpgXTP0MUbrxldbJ7lY6sR_01S7YaITspxO3-g01fwU",
            ),
            "notifications.unregister" to Call.UnregisterPush(
                "SHA256:lbmsoA0yIEcEiVDRnMWuzm+nV+3ZEEpVIURqFoeSspg",
                "AAAAC3NzaC1lZDI1NTE5AAAAQBcaHcZrBaMongbVk6AkH0ScqsaNYGs5LoTbs_DIDIf9pZy2f1qJS6a8lgVM98tyxJN4uyoNW2YWkGpo4wPJaAc",
            ),
        )
        val clients = recordings.filter { it.direction == "client" }
        val encoded = mutableSetOf<String>()
        for (recording in clients) {
            val expected = recording.message
            val actual = when (recording.name) {
                "hello" -> encodeHello("cagents-android", "1.0.0")
                else -> {
                    val call = calls[recording.name] ?: continue
                    encodeRequest(expected["id"]!!.jsonPrimitive.long, call)
                }
            }
            assertEquals(expected, Json.parseToJsonElement(actual), recording.name)
            encoded += recording.name
        }
        assertEquals(calls.keys + "hello", encoded, "every op the app sends has a recording")
    }

    @Test
    fun aCommandApprovalInPartsKeepsItsReasonAndItsCommandApart() {
        val request = event<Event.Conversation>("event conversation approval command parts").update.state.requests.single()
        val decision = Decision(request)
        assertEquals("Record where the build runs.\nIt has to be written by hand.", decision.prose)
        assertEquals("printf 'Working directory: /tmp\\n' > NOTES.md\nWorking directory: /fake", decision.literal?.text)
        assertEquals(listOf("Folder" to "/srv/app"), decision.details.map { it.label to it.value })
        assertEquals("decision-0", decision.primary?.id)
        assertTrue(decision.recommendsPrimary)
    }

    @Test
    fun aRepeatedDatedModelNamesTheAliasItRepeats() {
        val update = event<Event.Conversation>("event conversation repeated dated model").update
        val models = assertNotNull(update.catalog).models
        assertEquals(
            listOf(
                ModelChoice("anthropic/claude-opus-4-5", "Claude Opus 4.5", listOf("low", "high")),
                ModelChoice("anthropic/claude-opus-4-5-20251101", "Claude Opus 4.5", listOf("low", "high"), repeats = "anthropic/claude-opus-4-5"),
            ),
            models,
        )
    }

    @Test
    fun queueTimingDecodesKnownUnknownAndNullWireValues() {
        val decode = { wire: String -> LenientJson.decodeFromString<dev.cagents.mobile.protocol.QueuedMessage>(wire).timing }
        assertEquals(QueueTiming.NextStep, decode("""{"id":"q1","text":"hi","timing":"next_step"}"""))
        assertEquals(QueueTiming.NextTurn, decode("""{"id":"q2","text":"hi","timing":"next_turn"}"""))
        assertEquals(QueueTiming.AfterCompaction, decode("""{"id":"q3","text":"hi","timing":"after_compaction"}"""))
        assertEquals(QueueTiming.Held, decode("""{"id":"q4","text":"hi","timing":"held"}"""))
        assertEquals(QueueTiming.Unknown, decode("""{"id":"q5","text":"hi","timing":"after_review"}"""))
        assertNull(decode("""{"id":"q6","text":"hi","timing":null}"""))
        assertNull(decode("""{"id":"q7","text":"hi"}"""))
    }
}

private val LenientJson = Json { ignoreUnknownKeys = true }

/** The welcome as the app read it before `features`. */
@Serializable
private data class InstalledWelcome(
    val api: Int,
    @SerialName("conversation_details") val conversationDetails: Boolean = false,
)
