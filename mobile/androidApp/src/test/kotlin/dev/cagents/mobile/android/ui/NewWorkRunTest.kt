package dev.cagents.mobile.android.ui

import androidx.compose.runtime.snapshots.Snapshot
import androidx.compose.ui.text.input.TextFieldValue
import dev.cagents.mobile.android.data.Draft
import dev.cagents.mobile.android.data.DraftKeeper
import dev.cagents.mobile.android.data.DraftStore
import dev.cagents.mobile.android.data.Drafts
import dev.cagents.mobile.android.data.KeptStart
import dev.cagents.mobile.android.data.StartStore
import dev.cagents.mobile.android.data.StartsUnderWay
import dev.cagents.mobile.client.Checkout
import dev.cagents.mobile.client.ConnectionLost
import dev.cagents.mobile.client.RequestFailed
import dev.cagents.mobile.client.StartMemory
import dev.cagents.mobile.client.StartPlace
import dev.cagents.mobile.client.StartRemote
import dev.cagents.mobile.client.StartRequest
import dev.cagents.mobile.client.StartedAgent
import dev.cagents.mobile.client.WorkStarter
import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.ImageAttachment
import dev.cagents.mobile.protocol.ErrorCode
import dev.cagents.mobile.protocol.RemoteError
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
    private var refusal: RemoteError? = null
    private val computer = object : StartRemote {
        override suspend fun createWorktree(project: String, branch: String) =
            refusal?.let { throw RequestFailed(it) } ?: branch
        override suspend fun createChannel(request: Call.CreateChannel) = request.channel.also { channels += it }
        override suspend fun startSession(request: Call.StartSession) =
            CompletableDeferred<StartedAgent>().also { asked += request to it }.await()
    }
    private val disk = object : StartStore {
        val held = mutableMapOf<String, String>()
        override fun all() = held.toMap()
        override fun write(key: String, value: String) = held.set(key, value)
        override fun remove(keys: Collection<String>) = keys.forEach(held::remove)
    }
    private var minted = 0
    private val shown = mutableListOf<String>()

    @AfterTest
    fun cleanUp() {
        dir.deleteRecursively()
    }

    /** One life of the app, which ending it cancels. */
    private inner class App(private val test: TestScope) {
        private val scope = CoroutineScope(test.coroutineContext + Job()) + StandardTestDispatcher(test.testScheduler)
        private val drafts = Drafts(DraftStore(dir), test, current = { DESK }, writer = StandardTestDispatcher(test.testScheduler))
        val runs = NewWorkRuns(StartsUnderWay(disk) { 1 }) { target, kept, finished, keep ->
            NewWorkRun(
                target.sheet, DraftKeeper(drafts, DESK, target.draft, scope), scope,
                WorkStarter(computer, { "id-${++minted}" }, kept?.memory ?: StartMemory()), kept?.error, finished,
                StartOptions(scope, { _, _ -> WorkOptions() }, { it.message.orEmpty() }), { it.message.orEmpty() },
                { started, _ -> shown += started.agent }, keep,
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

    @Test
    fun aRefusedBranchIsNamedUntilTheNextTry() = runTest {
        val app = app()
        val run = app.sheet("a")
        type(run, PROMPT)
        val onBranch = request.copy(place = StartPlace.NewChannel("shop", "", Checkout.NewWorktree("fix/totals")))
        // Only a refusal of the worktree itself is about its branch.
        for ((code, named) in listOf(ErrorCode.Unavailable to null, ErrorCode.BadRequest to "fix/totals")) {
            refusal = RemoteError(code, "No.")
            run.start(onBranch, "Claude Code")
            while (run.progress.value.busy) settle()
            assertEquals("No." to named, run.progress.value.error to run.progress.value.refusedBranch)
        }
        refusal = null
        run.start(onBranch, "Claude Code")
        assertNull(run.progress.value.refusedBranch)
        asks(1)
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
    fun aMessagesPhotosGoAndStayWithIt() = runTest {
        val photo = ImageAttachment("error.png", "iVBORw0KGgo=")
        DraftStore(dir).save(DESK, NEW_CHAT, Draft(PROMPT, listOf(photo)))
        val ended = app()
        val run = ended.sheet("a")
        assertEquals(listOf(photo), run.photos.images)
        run.start(request.copy(images = run.photos.images), "Claude Code")
        asks(1)
        ended.cancel()
        advanceUntilIdle()

        val app = app()
        val next = app.sheet("b")
        assertFalse(next.progress.value.memory.lacksPrompt(next.prompt, next.photos.images))
        next.start(request.copy(images = next.photos.images), "Claude Code")
        asks(2)
        assertEquals(asked[0].first, asked[1].first)
        assertEquals(listOf(photo), asked[1].first.images)
        asked[1].second.complete(StartedAgent("a1"))
        while (next.progress.value.started == null) settle()
        settle()
        assertNull(kept())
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
}
