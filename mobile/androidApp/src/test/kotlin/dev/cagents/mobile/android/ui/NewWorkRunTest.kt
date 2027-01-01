package dev.cagents.mobile.android.ui

import androidx.compose.runtime.snapshots.Snapshot
import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.input.TextFieldValue
import dev.cagents.mobile.android.data.Draft
import dev.cagents.mobile.android.data.DraftKeeper
import dev.cagents.mobile.android.data.DraftStore
import dev.cagents.mobile.android.data.Drafts
import dev.cagents.mobile.android.data.KeptStart
import dev.cagents.mobile.android.data.StartStore
import dev.cagents.mobile.android.data.StartsUnderWay
import dev.cagents.mobile.client.AgentChoice
import dev.cagents.mobile.client.Checkout
import dev.cagents.mobile.client.ConnectionLost
import dev.cagents.mobile.client.OutgoingFile
import dev.cagents.mobile.client.RequestFailed
import dev.cagents.mobile.client.StartMemory
import dev.cagents.mobile.client.StartPlace
import dev.cagents.mobile.client.StartRemote
import dev.cagents.mobile.client.StartRequest
import dev.cagents.mobile.client.StartedAgent
import dev.cagents.mobile.client.WorkStarter
import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.Catalog
import dev.cagents.mobile.protocol.ErrorCode
import dev.cagents.mobile.protocol.ImageAttachment
import dev.cagents.mobile.protocol.RemoteError
import dev.cagents.mobile.protocol.SlashCommand
import dev.cagents.mobile.protocol.Surface
import dev.cagents.mobile.protocol.WorkOptions
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.Job
import kotlinx.coroutines.cancel
import kotlinx.coroutines.plus
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.advanceUntilIdle
import kotlinx.coroutines.test.runTest
import java.io.File
import java.nio.file.Files
import kotlin.test.AfterTest
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNotNull
import kotlin.test.assertNotSame
import kotlin.test.assertNull
import kotlin.test.assertSame
import kotlin.test.assertTrue

private const val DESK = "desk"
private const val NEW_CHAT = "new-chat"
private const val PROMPT = "Fix the invoice totals."

/** The first message and the start it goes with, across sheets, failures and the app being ended. */
@OptIn(ExperimentalCoroutinesApi::class)
class NewWorkRunTest {
    private val dir: File = Files.createTempDirectory("drafts").toFile()
    private val request = StartRequest(StartPlace.NewChannel("shop", "", Checkout.Main), Surface.Chat, "claude", null, PROMPT)

    /** Each agent asked for, to answer as the test needs. */
    private val asked = mutableListOf<Pair<Call.StartSession, CompletableDeferred<StartedAgent>>>()
    private val channels = mutableListOf<String>()
    private val computer = object : StartRemote {
        override suspend fun createWorktree(project: String, branch: String) = branch
        override suspend fun createChannel(request: Call.CreateChannel) = request.channel.also { channels += it }
        override suspend fun startSession(request: Call.StartSession) =
            CompletableDeferred<StartedAgent>().also { asked += request to it }.await()
        override suspend fun startAttached(request: Call.StartAttached) =
            CompletableDeferred<StartedAgent>().also { askedAttached += request to it }.await()
        override suspend fun <T> staged(
        files: List<OutgoingFile>,
        progress: (Float?) -> Unit,
        lost: (Exception) -> Boolean,
        then: suspend (uploads: List<String>) -> T,
    ): T {
            progress(0f)
            uploaded.await()
            progress(null)
            return then(files.map { it.id })
        }
    }

    /** The files have reached the computer. */
    private var uploaded = CompletableDeferred<Unit>()
    private val askedAttached = mutableListOf<Pair<Call.StartAttached, CompletableDeferred<StartedAgent>>>()
    private val photo = ImageAttachment("screen.png", "c2NyZWVu")

    /** What the person wrote, with a photo and a file, as it is kept. */
    private fun withFiles(text: String = PROMPT): Draft {
        val store = DraftStore(dir)
        val file = assertNotNull(store.take("build.log", 100, "failed".byteInputStream()))
        return Draft(text, listOf(photo), files = listOf(file)).also { store.save(DESK, NEW_CHAT, it) }
    }

    /** What the sheet asks for with [run]'s message. */
    private fun requestOf(run: NewWorkRun) = request.copy(images = run.attached.images, files = run.attached.outgoing)
    private val disk = object : StartStore {
        val held = mutableMapOf<String, String>()
        override fun all() = held.toMap()
        override fun write(key: String, value: String) = held.set(key, value)
        override fun remove(keys: Collection<String>) = keys.forEach(held::remove)
    }
    private var minted = 0
    private var optionReads = 0
    private var optionsFail = false
    private val shown = mutableListOf<String>()
    private val used = mutableListOf<AgentChoice>()

    @AfterTest
    fun cleanUp() {
        dir.deleteRecursively()
    }

    /** One life of the app, which ending it cancels. */
    private inner class App(private val test: TestScope) {
        private val scope = CoroutineScope(test.coroutineContext + Job()) + StandardTestDispatcher(test.testScheduler)
        private val drafts = Drafts(DraftStore(dir), test, known = { it == DESK }, writer = StandardTestDispatcher(test.testScheduler))
        val runs = NewWorkRuns(StartsUnderWay(disk) { 1 }) { target, kept, finished, keep ->
            NewWorkRun(
                target.sheet, DraftKeeper(drafts, DESK, target.draft, scope), drafts, scope,
                WorkStarter(computer, { "id-${++minted}" }, kept?.memory ?: StartMemory()), kept?.error, finished,
                StartOptions(scope, { _, _, fresh -> if (optionsFail) error("No such worktree.") else WorkOptions().also { if (!fresh) optionReads++ } }, { it.message.orEmpty() }), StartCommands(scope) { Catalog() }, { it.message.orEmpty() },
                { started, _ -> shown += started.agent }, keep, { agent, _ -> used += agent },
                target.about,
            )
        }

        fun sheet(id: String, computer: String = DESK, channel: String? = null) =
            runs.open(NewWorkTarget(id, null, channel), computer).also { test.advanceUntilIdle() }

        fun cancel() = scope.cancel()
    }

    private fun TestScope.app() = App(this)

    private fun kept() = DraftStore(dir).load(DESK, NEW_CHAT)

    private fun TestScope.type(run: NewWorkRun, text: String) {
        run.input = TextFieldValue(text)
        Snapshot.sendApplyNotifications()
        advanceUntilIdle()
    }

    /** The start runs on, while its disk writes leave the test's own dispatcher. */
    private suspend fun TestScope.asks(count: Int) {
        while (asked.size < count) settle()
    }

    private suspend fun TestScope.settle() {
        advanceUntilIdle()
        kotlinx.coroutines.withContext(kotlinx.coroutines.Dispatchers.IO) { Thread.sleep(1) }
        advanceUntilIdle()
    }

    @Test
    fun aMessageNotSentIsThereTheNextTime() = runTest {
        val app = app()
        val first = app.sheet("a")
        assertTrue(first.restored)
        first.input = TextFieldValue(PROMPT)
        // Closed at once, before typing has paused.
        app.runs.close("a")
        advanceUntilIdle()
        assertEquals(PROMPT, app.sheet("b").prompt)
        app.cancel()
    }

    @Test
    fun aMessageGoesWithTheAgentItStarted() = runTest {
        val app = app()
        val run = app.sheet("a")
        type(run, PROMPT)
        assertEquals(Draft(PROMPT), kept())
        run.start(request, "Claude Code")
        // Pressed twice, it starts one.
        run.start(request, "Claude Code")
        asks(1)
        assertTrue(run.progress.value.busy)
        asked[0].second.complete(StartedAgent("a1"))
        while (run.progress.value.started == null) settle()
        app.runs.close("a")
        settle()
        assertNull(kept())
        assertEquals(listOf("a1"), shown)
        assertEquals(1, asked.size)
        app.cancel()
    }

    @Test
    fun theNextChatStartsAsTheLastThatDid() = runTest {
        val app = app()
        val run = app.sheet("a")
        assertTrue(run.untouched)
        run.options.load("shop", null)
        type(run, PROMPT)
        assertFalse(run.untouched)
        run.start(request, "Claude Code")
        asks(1)
        asked[0].second.completeExceptionally(RequestFailed(RemoteError(ErrorCode.BadRequest, "No such model.")))
        while (run.progress.value.busy) settle()
        assertEquals(emptyList(), used)
        // What was written stays, to send again.
        assertEquals("No such model.", run.progress.value.error)
        assertEquals(PROMPT, run.prompt)
        assertEquals(Draft(PROMPT), kept())
        val other = request.copy(provider = "codex", model = "gpt-5", reasoning = "high")
        run.start(other, "Codex")
        asks(2)
        asked[1].second.complete(StartedAgent("a1"))
        while (run.progress.value.started == null) settle()
        assertEquals(listOf(AgentChoice(Surface.Chat, "codex", model = "gpt-5", reasoning = "high")), used)
        app.cancel()
    }

    @Test
    fun photosAndFilesAreKeptAndGoWithTheAgentTheyStarted() = runTest {
        val draft = withFiles()
        val app = app()
        val run = app.sheet("a")
        assertEquals(draft.images, run.attached.images)
        assertEquals(draft.files, run.attached.files)
        uploaded.complete(Unit)
        run.start(requestOf(run), "Claude Code")
        while (askedAttached.isEmpty()) settle()
        assertEquals(draft.files.map { it.id }, askedAttached[0].first.files)
        assertEquals(draft.images, askedAttached[0].first.images)
        askedAttached[0].second.complete(StartedAgent("a1"))
        while (run.progress.value.started == null) settle()
        settle()
        assertNull(kept())
        app.cancel()
    }

    @Test
    fun stoppingTheFilesLeavesTheMessageToChange() = runTest {
        val draft = withFiles()
        val app = app()
        val run = app.sheet("a")
        run.start(requestOf(run), "Claude Code")
        while (run.progress.value.filesSent == null) settle()
        run.stopFiles()
        while (run.progress.value.busy) settle()
        assertNull(run.progress.value.filesSent)
        assertNull(run.progress.value.error)
        assertFalse(run.progress.value.memory.placeFixed)
        assertFalse(run.progress.value.memory.agentFixed)
        assertEquals(emptyList(), channels)
        assertEquals(draft, kept())
        app.cancel()
    }

    @Test
    fun aStartWithFilesTheAppWasEndedInCarriesOnWithThem() = runTest {
        withFiles("")
        val ended = app()
        val run = ended.sheet("a")
        uploaded.complete(Unit)
        val asks = requestOf(run).copy(prompt = "screen.png, build.log")
        run.start(asks, "Claude Code")
        while (askedAttached.isEmpty()) settle()
        ended.cancel()
        advanceUntilIdle()

        val app = app()
        val next = app.sheet("b")
        assertTrue(next.progress.value.memory.agentFixed)
        assertFalse(next.progress.value.memory.lacksPrompt(next.prompt, next.attached.images, next.attached.outgoing))
        assertTrue(next.progress.value.memory.lacksPrompt(next.prompt))
        next.start(requestOf(next).copy(prompt = asks.prompt), "Claude Code")
        while (askedAttached.size < 2) settle()
        assertEquals(askedAttached[0].first, askedAttached[1].first)
        app.cancel()
    }

    @Test
    fun aCommandWaitsForItsFilesToGoButNeverHoldsARetry() = runTest {
        withFiles("/deploy now")
        val app = app()
        val run = app.sheet("a")
        val listed = Catalog(commands = listOf(SlashCommand("deploy")))
        fun waits(catalog: Catalog = listed) = run.waitsForFiles(run.progress.value, catalog, commands = true)
        assertTrue(waits())
        // Not known for a command yet, it goes, and the answer is lost.
        assertFalse(waits(Catalog()))
        uploaded.complete(Unit)
        run.start(requestOf(run).copy(prompt = run.prompt), "Claude Code")
        while (askedAttached.isEmpty()) settle()
        askedAttached[0].second.completeExceptionally(ConnectionLost("Lost"))
        while (run.progress.value.busy) settle()
        assertTrue(run.progress.value.memory.agentUnsure)
        assertFalse(run.writable(run.progress.value))
        assertFalse(waits(), "the retry finds out what became of it")
        run.startOver()
        while (run.progress.value.busy || run.progress.value.memory.agentUnsure) settle()
        assertTrue(waits())
        app.cancel()
    }

    @Test
    fun aFailedStartOffersNoCommandsUntilItsMessageIsFirstEdited() = runTest {
        val ended = app()
        val run = ended.sheet("a")
        fun suggests(of: NewWorkRun = run) = of.suggests(of.progress.value)
        type(run, "/init")
        assertTrue(suggests())
        run.start(request.copy(prompt = "/init"), "Claude Code")
        asks(1)
        assertFalse(suggests())
        asked[0].second.completeExceptionally(RequestFailed(RemoteError(ErrorCode.BadRequest, "Not now.")))
        while (run.progress.value.busy) settle()
        assertEquals("Not now.", run.progress.value.error)
        assertTrue(run.writable(run.progress.value))
        assertFalse(suggests())
        type(run, "/in")
        assertTrue(suggests())
        // Back at the words that failed, the error has been seen.
        type(run, "/init")
        assertTrue(suggests())
        ended.cancel()
        advanceUntilIdle()

        // Back after the app was ended, the error shows again.
        val app = app()
        val next = app.sheet("b")
        assertEquals("Not now.", next.progress.value.error)
        assertFalse(suggests(next))
        type(next, "/")
        assertTrue(suggests(next))
        app.cancel()
    }

    @Test
    fun everyErrorKeepsTheCommandsAwayUntilTheMessageIsEdited() = runTest {
        val app = app()
        val run = app.sheet("a")
        fun suggests() = run.suggests(run.progress.value)
        type(run, "/re")
        val errors = mapOf<String, () -> Unit>(
            "what can start there couldn't be read" to { run.options.load("shop", "gone", again = true) },
            "a file couldn't be added" to {
                run.attached.dismissError()
                Snapshot.sendApplyNotifications()
                advanceUntilIdle()
                run.attached.say("build.log is empty.")
                Snapshot.sendApplyNotifications()
            },
        )
        optionsFail = true
        errors.forEach { (what, happens) ->
            // The same one again hides them again.
            repeat(2) {
                assertTrue(suggests(), what)
                happens()
                advanceUntilIdle()
                assertFalse(suggests(), what)
                // Moving the cursor edits nothing.
                run.input = TextFieldValue(run.prompt, TextRange(0))
                assertFalse(suggests(), what)
                type(run, "/rev")
                assertTrue(suggests(), what)
                type(run, "/re")
            }
        }
        // Gone by themselves, they leave nothing to see.
        run.attached.dismissError()
        Snapshot.sendApplyNotifications()
        run.options.load("shop", null)
        advanceUntilIdle()
        assertFalse(suggests())
        optionsFail = false
        run.options.load("shop", null, again = true)
        advanceUntilIdle()
        assertTrue(suggests())
        app.cancel()
    }

    /** Adds a photo to [run]'s message that is read once the answer is completed. */
    private fun TestScope.reading(run: NewWorkRun): CompletableDeferred<ImageAttachment> {
        val read = CompletableDeferred<ImageAttachment>()
        run.attached.addPhotos(listOf("camera"), limit = 5, done = {}) { read.await() }
        advanceUntilIdle()
        assertTrue(run.attached.reading)
        return read
    }

    private suspend fun TestScope.finish(run: NewWorkRun, read: CompletableDeferred<ImageAttachment>) {
        read.complete(photo)
        while (run.attached.reading) settle()
        Snapshot.sendApplyNotifications()
        settle()
    }

    @Test
    fun aPhotoStillBeingReadAsTheSheetClosesIsKept() = runTest {
        val app = app()
        val run = app.sheet("a")
        type(run, PROMPT)
        val read = reading(run)
        app.runs.close("a")
        advanceUntilIdle()
        finish(run, read)
        assertEquals(listOf(photo), kept()?.images)
        val next = app.sheet("b")
        assertNotSame(run, next)
        assertEquals(listOf(photo), next.attached.images)
        assertEquals(PROMPT, next.prompt)
        app.cancel()
    }

    @Test
    fun aSheetOpenedAgainMeanwhileGetsThePhotoBeingRead() = runTest {
        val app = app()
        val run = app.sheet("a")
        val read = reading(run)
        app.runs.close("a")
        assertSame(run, app.sheet("b"))
        finish(run, read)
        assertEquals(listOf(photo), run.attached.images)
        // It is still this sheet's: what is typed next is kept.
        type(run, "Look at this")
        app.runs.close("b")
        settle()
        assertEquals("Look at this", kept()?.text)
        app.cancel()
    }

    @Test
    fun whatWasAddedGoesOnToAnotherSheetWholeOrStays() = runTest {
        withFiles("Look")
        val app = app()
        val from = app.sheet("a")
        val to = app.sheet("b", channel = "c1")
        assertTrue(to.take(from.prompt, from.attached))
        assertEquals("Look", to.prompt)
        assertEquals(from.attached.files, to.attached.files)
        repeat(4) { assertTrue(to.take("", from.attached)) }
        // Five photos go with one message, and none is left behind without a word.
        assertFalse(to.take("More", from.attached))
        assertEquals("Look", to.prompt)
        assertEquals(5, to.attached.images.size)
        assertEquals("Up to 5 photos go with one message.", to.attached.error)
        from.handedOver()
        settle()
        assertNull(kept())
        assertTrue(from.attached.isEmpty)
        app.cancel()
    }

    @Test
    fun aRefusedStartKeepsItsMessage() = runTest {
        val app = app()
        val run = app.sheet("a")
        type(run, PROMPT)
        run.start(request, "Claude Code")
        asks(1)
        asked[0].second.completeExceptionally(RequestFailed(RemoteError(ErrorCode.Unavailable, "Busy.")))
        while (run.progress.value.busy) settle()
        assertEquals("Busy.", run.progress.value.error)
        app.runs.close("a")
        settle()
        assertEquals(Draft(PROMPT), kept())
        app.cancel()
    }

    /** What it offers may have changed since the sheet opened, which the person has to see to start. */
    @Test
    fun aRefusedAgentShowsWhatTheComputerOffersNow() = runTest {
        val app = app()
        val run = app.sheet("a")
        type(run, PROMPT)
        run.options.load("shop", null)
        advanceUntilIdle()
        assertEquals(1, optionReads)
        run.start(request, "Claude Code")
        asks(1)
        asked[0].second.completeExceptionally(RequestFailed(RemoteError(ErrorCode.NotAllowed, "Choose its permissions to start.")))
        while (run.progress.value.busy) settle()
        settle()
        assertEquals(2, optionReads)
        assertTrue(run.options.state.value.answers("shop", null))
        assertEquals("Choose its permissions to start.", run.progress.value.error)
        app.cancel()
    }

    @Test
    fun theNextSheetCarriesOnWithAStartTheAppWasEndedIn() = runTest {
        val ended = app()
        val run = ended.sheet("a")
        type(run, PROMPT)
        run.start(request, "Claude Code")
        asks(1)
        ended.cancel()
        advanceUntilIdle()

        val app = app()
        val next = app.sheet("b")
        assertEquals(PROMPT, next.prompt)
        assertNotNull(next.progress.value.error)
        assertTrue(next.progress.value.memory.agentFixed)
        assertFalse(next.progress.value.memory.lacksPrompt(next.prompt))
        next.start(request, "Claude Code")
        asks(2)
        // The same request again, which the computer answers without starting another.
        assertEquals(asked[0].first, asked[1].first)
        assertEquals(1, channels.size)
        app.cancel()
    }

    @Test
    fun aStartThatWentThroughAsTheAppEndedLeavesNothingToSend() = runTest {
        val ended = app()
        val run = ended.sheet("a")
        type(run, PROMPT)
        run.start(request, "Claude Code")
        asks(1)
        asked[0].second.complete(StartedAgent("a1"))
        while (run.progress.value.started == null) settle()
        ended.cancel()
        // Ended before the draft was let go.
        DraftStore(dir).save(DESK, NEW_CHAT, Draft(PROMPT))

        val app = app()
        val next = app.sheet("b")
        assertEquals("", next.prompt)
        assertNull(next.progress.value.started)
        assertNull(next.progress.value.error)
        advanceUntilIdle()
        assertNull(kept())
        assertEquals(emptyMap(), disk.held.filterKeys { it == "a" })
        app.cancel()
    }

    @Test
    fun anotherSheetWithTheMessageShowsTheStartUnderWay() = runTest {
        val app = app()
        val run = app.sheet("a")
        type(run, PROMPT)
        run.start(request, "Claude Code")
        asks(1)
        // A notification took the person to another screen, where they press New chat.
        assertSame(run, app.sheet("b"))
        asked[0].second.completeExceptionally(RequestFailed(RemoteError(ErrorCode.Unavailable, "Busy.")))
        while (run.progress.value.busy) settle()
        // The other screen is back.
        assertSame(run, app.sheet("a"))
        assertEquals("Busy.", run.progress.value.error)
        app.runs.close("b")
        settle()
        assertEquals(emptyMap(), disk.held)
        app.cancel()
    }

    @Test
    fun aStartThatWentThroughOutOfSightWaitsForItsOwnSheet() = runTest {
        val app = app()
        val run = app.sheet("a")
        type(run, PROMPT)
        run.start(request, "Claude Code")
        asks(1)
        asked[0].second.complete(StartedAgent("a1"))
        while (run.progress.value.started == null) settle()
        val next = app.sheet("b")
        assertNotSame(run, next)
        assertEquals("", next.prompt)
        assertNull(next.progress.value.error)
        assertSame(run, app.sheet("a"))
        app.cancel()
    }

    @Test
    fun aStartIsNotCarriedOnForAnotherComputerOrChannel() = runTest {
        val ended = app()
        val run = ended.sheet("a")
        type(run, PROMPT)
        run.start(request, "Claude Code")
        asks(1)
        ended.cancel()
        advanceUntilIdle()

        val app = app()
        assertFalse(app.sheet("b", computer = "laptop").progress.value.memory.agentFixed)
        assertFalse(app.sheet("c", channel = "c1").progress.value.memory.agentFixed)
        assertTrue(app.sheet("d").progress.value.memory.agentFixed)
        app.cancel()
    }

    @Test
    fun onlyAStartThatMayHaveMadeSomethingIsCarriedOn() = runTest {
        val starts = StartsUnderWay(disk) { 1 }
        starts.write("refused", NEW_CHAT, StartMemory(), "Busy.")
        starts.write("elsewhere", "new-chat/c1", StartMemory(placeUnsure = true, place = StartPlace.NewChannel("shop", "", Checkout.Main)), null)
        assertNull(starts.takeOver(NEW_CHAT, "b"))
        assertEquals(setOf("elsewhere"), disk.held.keys)
        assertNotNull(starts.takeOver("new-chat/c1", "c"))
        assertEquals(setOf("c"), disk.held.keys)
        assertEquals<KeptStart?>(starts.read("c"), StartsUnderWay(disk) { 1 }.read("c"))
    }

    @Test
    fun aChatAboutAPieceOfWorkBeginsByNamingItOnce() = runTest {
        val app = app()
        fun open(sheet: String) = app.runs.open(NewWorkTarget(sheet, null, about = "https://example.com/pull/7"), DESK).also { advanceUntilIdle() }
        val run = open("one")
        assertEquals("https://example.com/pull/7\n\n", run.prompt)
        // Nothing of the person's yet, it is no draft, and nothing to hand to another computer's sheet.
        assertEquals("", run.written)
        run.keepDraft()
        advanceUntilIdle()
        assertEquals(null, DraftStore(dir).load(DESK, "new-chat/about https://example.com/pull/7"))
        type(run, run.prompt + "Is it safe?")
        app.runs.close("one")
        advanceUntilIdle()
        assertEquals("https://example.com/pull/7\n\nIs it safe?", open("two").prompt)
    }

    @Test
    fun recoveryUnifiesStartAndOptionsFailuresWithoutDuplicateTryAgain() {
        assertNull(
            newWorkRecovery(
                startError = null,
                optionsError = null,
                canStart = true,
                canReload = true,
                canStartOver = false,
                canUseMainCheckout = false,
            ),
        )
        val startOnly = assertNotNull(
            newWorkRecovery(
                startError = "That model is no longer offered.",
                optionsError = null,
                canStart = true,
                canReload = true,
                canStartOver = true,
                canUseMainCheckout = true,
            ),
        )
        assertEquals("Try again", startOnly.actionLabel)
        assertFalse(startOnly.refreshesOptions)
        assertNull(startOnly.secondary)
        assertTrue(startOnly.canStartOver)
        assertFalse(startOnly.canUseMainCheckout)
        assertTrue(startOnly.actionEnabled)

        val optionsOnly = assertNotNull(
            newWorkRecovery(
                startError = null,
                optionsError = "Worktree not found.",
                canStart = false,
                canReload = true,
                canStartOver = false,
                canUseMainCheckout = true,
            ),
        )
        assertEquals("Refresh options", optionsOnly.actionLabel)
        assertTrue(optionsOnly.refreshesOptions)
        assertNull(optionsOnly.secondary)
        assertTrue(optionsOnly.canUseMainCheckout)
        assertTrue(optionsOnly.actionEnabled)

        val bothDifferent = assertNotNull(
            newWorkRecovery(
                startError = "That model is no longer offered.",
                optionsError = "Connection lost.",
                canStart = false,
                canReload = true,
                canStartOver = true,
                canUseMainCheckout = true,
            ),
        )
        assertEquals("That model is no longer offered.", bothDifferent.primary)
        assertEquals("Couldn't refresh options: Connection lost.", bothDifferent.secondary)
        assertEquals("Refresh options", bothDifferent.actionLabel)
        assertTrue(bothDifferent.refreshesOptions)
        assertTrue(bothDifferent.canStartOver)
        assertTrue(bothDifferent.canUseMainCheckout)
        assertTrue(bothDifferent.actionEnabled)

        val bothSame = assertNotNull(
            newWorkRecovery(
                startError = "Connection lost.",
                optionsError = "Connection lost.",
                canStart = false,
                canReload = true,
                canStartOver = false,
                canUseMainCheckout = false,
            ),
        )
        assertEquals("Connection lost.", bothSame.primary)
        assertEquals("Couldn't refresh options.", bothSame.secondary)
        assertEquals("Refresh options", bothSame.actionLabel)
    }
}
