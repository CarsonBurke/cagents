package dev.cagents.mobile.android.ui

import dev.cagents.mobile.android.data.Draft
import dev.cagents.mobile.android.data.DraftFile
import dev.cagents.mobile.android.data.DraftStore
import dev.cagents.mobile.android.data.Drafts
import dev.cagents.mobile.android.data.SendsUnderWay
import dev.cagents.mobile.android.data.SentMessage
import dev.cagents.mobile.android.data.StartStore
import dev.cagents.mobile.client.ConnectionLost
import dev.cagents.mobile.client.RequestFailed
import dev.cagents.mobile.protocol.ErrorCode
import dev.cagents.mobile.protocol.ImageAttachment
import dev.cagents.mobile.protocol.MessageOutcome
import dev.cagents.mobile.protocol.RemoteError
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.async
import kotlinx.coroutines.awaitCancellation
import kotlinx.coroutines.launch
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.advanceUntilIdle
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import java.io.File
import java.nio.file.Files
import kotlin.test.AfterTest
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFailsWith
import kotlin.test.assertFalse
import kotlin.test.assertNull
import kotlin.test.assertTrue
import kotlin.time.Duration.Companion.days

private const val DESK = "desk"
private const val S = "session"

@OptIn(ExperimentalCoroutinesApi::class)
class UnconfirmedMessagesTest {
    private val dir: File = Files.createTempDirectory("drafts").toFile()
    private val disk = mutableMapOf<String, String>()
    private val store = object : StartStore {
        override fun all() = disk.toMap()
        override fun write(key: String, value: String) {
            disk[key] = value
        }
        override fun remove(keys: Collection<String>) {
            disk -= keys.toSet()
        }
    }
    private val said = mutableListOf<String>()
    private val takenOff = mutableListOf<Pair<String, Draft>>()

    /** Runs while a message that arrived is being taken off its draft. */
    private var whileTakingOff: () -> Unit = {}
    private var keys = 0
    private var now = 1_000L

    @AfterTest
    fun cleanUp() {
        dir.deleteRecursively()
    }

    private class App(val messages: UnconfirmedMessages, val drafts: Drafts) {
        val left get() = messages.left.value
        val only get() = left.single()
    }

    /** The app as it starts, with what an earlier one left on the phone. */
    private fun TestScope.app(computer: String = DESK): App {
        val writer = StandardTestDispatcher(testScheduler)
        val drafts = Drafts(DraftStore(dir), this, known = { it == computer }, writer = writer)
        val messages = UnconfirmedMessages(SendsUnderWay(store, this, { now }, writer), drafts, { "key ${++keys}" }, { now }, writer, said::add) { session, sent ->
            takenOff += session to sent
            whileTakingOff()
        }
        messages.load(computer)
        return App(messages, drafts)
    }

    /** Sends [draft] as far as its key. */
    private suspend fun App.begin(draft: Draft): String {
        drafts.save(DESK, S, draft)
        return messages.begin(DESK, S, "Fix login", draft)
    }

    private fun kept(session: String = S) = DraftStore(dir).load(DESK, session)

    @Test
    fun aMessageTheComputerTookLeavesNothing() = runTest {
        val app = app()
        val key = app.begin(Draft("hello"))
        app.messages.goes(key, "service")
        app.messages.ended(key)
        advanceUntilIdle()
        assertEquals(emptyList(), app().left)
        assertEquals(emptyMap(), disk)
    }

    @Test
    fun anAppEndedWhileFilesGoSaysTheMessageWasNotSent() = runTest {
        app().begin(Draft("hello", files = listOf(DraftFile("id", "build.log", 3, "digest"))))
        val left = app().only
        assertTrue(left.untold)
        assertFalse(left.maybeSent)
        assertFalse(left.askable)
        assertEquals(listOf("Fix login", "hello", "build.log"), left.message.run { listOf(chat, text, files.single().name) })
    }

    @Test
    fun anAppEndedOnceTheMessageWentSaysItMayHaveBeenSent() = runTest {
        val before = app()
        before.messages.goes(before.begin(Draft("hello")), null)
        val left = app().only
        assertTrue(left.maybeSent)
        assertFalse(left.askable, "an older computer can't say")
    }

    @Test
    fun aMessageThatArrivedIsNoDraftAnyMore() = runTest {
        val before = app()
        before.messages.goes(before.begin(Draft("hello")), "service")
        val app = app()
        app.messages.resolve { key, service ->
            assertEquals("key 1" to "service", key to service)
            MessageOutcome.Sent
        }
        advanceUntilIdle()
        assertEquals(emptyList(), app.left)
        assertNull(kept())
        assertEquals(emptyMap(), disk)
        assertEquals(listOf("Your message to “Fix login” was sent."), said)
    }

    @Test
    fun whatWasWrittenSinceStaysWhenTheMessageArrived() = runTest {
        val before = app()
        before.messages.goes(before.begin(Draft("hello")), "service")
        before.drafts.save(DESK, S, Draft("hello again"))
        app().messages.resolve { _, _ -> MessageOutcome.Sent }
        advanceUntilIdle()
        assertEquals(Draft("hello again"), kept())
    }

    /** The app ended while the message was on its way and another was being written. */
    @Test
    fun onlyTheMessageThatArrivedLeavesWhatWasWrittenAfterIt() = runTest {
        val before = app()
        before.messages.goes(before.begin(Draft("hello")), "service")
        before.drafts.save(DESK, S, Draft("hello\n\nand the tests"))
        val app = app()
        assertTrue(app.messages.inChat(app.only.message))
        app.messages.resolve { _, _ -> MessageOutcome.Sent }
        advanceUntilIdle()
        assertEquals(Draft("and the tests"), kept())
        assertEquals(listOf(S to Draft("hello")), takenOff)
    }

    @Test
    fun aMessageThatMayHaveArrivedDoesNotGoAgainWithWhatWasWrittenAfterIt() = runTest {
        val app = app()
        val first = app.lose(Draft("hello"))
        val both = Draft("hello\n\nand the tests")
        assertEquals(Before.Doubt(first), app.before(both) { MessageOutcome.Unknown })
    }

    @Test
    fun aMessageThatNeverArrivedStaysADraftAndSaysSoAlsoNextTime() = runTest {
        val before = app()
        before.messages.goes(before.begin(Draft("hello")), "service")
        val app = app()
        app.messages.resolve { _, _ -> MessageOutcome.NotSent }
        advanceUntilIdle()
        assertFalse(app.only.maybeSent)
        assertFalse(app().only.maybeSent)
        assertEquals(Draft("hello"), kept())
    }

    @Test
    fun aMessageNobodyCanTellOfMayHaveBeenSentAndIsNotAskedAboutAgain() = runTest {
        val before = app()
        before.messages.goes(before.begin(Draft("hello")), "service")
        val app = app()
        app.messages.resolve { _, _ -> MessageOutcome.Unknown }
        assertTrue(app.only.maybeSent)
        assertFalse(app.only.askable)
        assertEquals(Draft("hello"), kept())
    }

    @Test
    fun aMessageOnlyItsChatsNoteToldOfIsSaidElsewhereOnceNobodyCanTell() = runTest {
        for (noteIn in listOf(S, "another", null)) {
            said.clear()
            val app = app()
            val key = app.begin(Draft("hello"))
            app.messages.goes(key, "service")
            app.messages.lost(key, told = true, noted = true)
            app.messages.noteIn = noteIn
            app.messages.resolve { _, _ -> MessageOutcome.Unknown }
            assertEquals(if (noteIn == S) 0 else 1, said.size, "with the note of $noteIn showing")
            app.messages.dismiss(key)
        }
    }

    @Test
    fun aMessageItsAgentHasYetToTakeIsAskedAboutUntilItHas() = runTest {
        val before = app()
        before.messages.goes(before.begin(Draft("hello")), "service")
        val app = app()
        val answers = ArrayDeque(
            listOf(
                { MessageOutcome.Pending },
                { throw RequestFailed(RemoteError(ErrorCode.Unavailable, "restarting")) },
                { MessageOutcome.Sent },
            ),
        )
        app.messages.resolve { _, _ -> answers.removeFirst()() }
        assertEquals(emptyList(), app.left)
    }

    @Test
    fun aConnectionLostWhileAskingLeavesTheQuestionForTheNext() = runTest {
        val before = app()
        before.messages.goes(before.begin(Draft("hello")), "service")
        val app = app()
        app.messages.resolve { _, _ -> throw ConnectionLost("gone") }
        assertTrue(app.only.askable)
    }

    /** The answer about the first would otherwise take the second's draft away as it goes. */
    @Test
    fun sendingAgainSettlesTheMessageBefore() = runTest {
        val app = app()
        val first = app.begin(Draft("hello"))
        app.messages.goes(first, "service")
        app.messages.lost(first, told = true)
        assertFalse(app.only.untold, "it was said as it happened")
        val asking = async {
            app.messages.resolve { _, _ ->
                app.begin(Draft("hello"))
                MessageOutcome.Sent
            }
        }
        asking.await()
        advanceUntilIdle()
        assertEquals(emptyList(), app.left)
        assertEquals(Draft("hello"), kept())
        assertEquals(emptyList(), said)
        assertEquals("key 2", app().only.message.key)
    }

    /** What sending [draft] from here finds of one before; [answers] what the computer says, each time it is asked. */
    private suspend fun App.before(draft: Draft, again: String? = null, session: String = S, answers: suspend () -> MessageOutcome) =
        messages.before(DESK, session, draft, again) { _, _ -> answers() }

    /** A message that went, and whose answer was lost, to a computer that can say. */
    private suspend fun App.lose(draft: Draft, service: String? = "service"): String {
        val key = begin(draft)
        messages.goes(key, service)
        messages.lost(key, told = true)
        return key
    }

    @Test
    fun sendingAMessageThatArrivedDoesNotSendItAgain() = runTest {
        val app = app()
        app.lose(Draft("hello"))
        assertEquals(Before.Arrived, app.before(Draft("hello")) { MessageOutcome.Sent })
        assertNull(kept(), "its draft goes before it is forgotten")
        assertEquals(emptyList(), app.left)
        assertEquals(listOf("Your message to “Fix login” was sent."), said)
    }

    @Test
    fun stoppingAMessageAsAnEarlierTryTurnsOutToHaveArrivedStillSettlesIt() = runTest {
        val app = app()
        app.lose(Draft("hello"))
        val sending = launch { app.before(Draft("hello")) { MessageOutcome.Sent } }
        whileTakingOff = { sending.cancel() }
        sending.join()
        advanceUntilIdle()
        assertEquals(emptyList(), app.left)
        assertNull(kept())
        assertEquals(listOf("Your message to “Fix login” was sent."), said)
    }

    @Test
    fun sendingAMessageThatNeverArrivedSendsItWithoutAWord() = runTest {
        val app = app()
        app.lose(Draft("hello"))
        assertEquals(Before.Clear, app.before(Draft("hello")) { MessageOutcome.NotSent })
        assertEquals(emptyList(), said)
        assertEquals(Draft("hello"), kept())
    }

    @Test
    fun sendingAMessageNobodyCanTellOfAsksThePersonFirst() = runTest {
        val app = app()
        val first = app.lose(Draft("hello"))
        assertEquals(Before.Doubt(first), app.before(Draft("hello")) { MessageOutcome.Unknown })
        // Nor does trying once more slip through.
        assertEquals(Before.Doubt(first), app.before(Draft("hello")) { error("it can't say") })
        assertEquals(Before.Clear, app.before(Draft("hello"), again = first) { error("the person has decided") })
        assertEquals(first, app.only.message.key, "it stays until the next has a record of its own")

        val old = app.lose(Draft("hello"), service = null)
        assertEquals(Before.Doubt(old), app.before(Draft("hello")) { error("an older computer can't say") })
    }

    @Test
    fun aCheckThatLastsLongAsksThePersonAndALateAnswerStillSettlesIt() = runTest {
        val app = app()
        val first = app.lose(Draft("hello"))
        val late = CompletableDeferred<MessageOutcome>()
        val resolving = async { app.messages.resolve { _, _ -> late.await() } }
        val start = testScheduler.currentTime
        assertEquals(Before.Doubt(first), app.before(Draft("hello")) { awaitCancellation() })
        assertEquals(UnconfirmedMessages.ANSWER_WAIT.inWholeMilliseconds, testScheduler.currentTime - start)
        // While the person is being asked.
        late.complete(MessageOutcome.Sent)
        resolving.await()
        assertEquals(emptyList(), app.left, "which takes the question back")
        assertNull(kept())
        assertEquals(listOf("Your message to “Fix login” was sent."), said)
    }

    @Test
    fun anAnswerTheAppGetsMeanwhileCountsForTheMessageBeingSent() = runTest {
        val app = app()
        app.lose(Draft("hello"))
        val sending = async { app.before(Draft("hello")) { awaitCancellation() } }
        runCurrent()
        app.messages.resolve { _, _ -> MessageOutcome.Sent }
        assertEquals(Before.Arrived, sending.await())
        assertEquals(1, said.size)
    }

    @Test
    fun aMessageStillPendingIsAskedAboutUntilTheComputerKnows() = runTest {
        val app = app()
        app.lose(Draft("hello"))
        val answers = ArrayDeque(listOf(MessageOutcome.Pending, MessageOutcome.Sent))
        assertEquals(Before.Arrived, app.before(Draft("hello")) { answers.removeFirst() })
    }

    @Test
    fun aLateAnswerAboutOneSentAgainLeavesTheNewOneAlone() = runTest {
        val app = app()
        val first = app.lose(Draft("hello"))
        val late = CompletableDeferred<MessageOutcome>()
        val resolving = async { app.messages.resolve { _, _ -> late.await() } }
        runCurrent()
        assertEquals(Before.Clear, app.before(Draft("hello"), again = first) { awaitCancellation() })
        val second = app.begin(Draft("hello"))
        late.complete(MessageOutcome.Sent)
        resolving.await()
        assertEquals(Draft("hello"), kept())
        assertEquals(emptyList(), said)
        app.messages.goes(second, "service")
        assertEquals(second, app().only.message.key)
    }

    @Test
    fun aConnectionLostDuringTheCheckSendsNothing() = runTest {
        val app = app()
        app.lose(Draft("hello"))
        assertFailsWith<ConnectionLost> { app.before(Draft("hello")) { throw ConnectionLost("gone", unsent = true) } }
        assertTrue(app.only.askable)
    }

    @Test
    fun anotherMessageOrChatIsNotHeldUp() = runTest {
        val app = app()
        app.lose(Draft("hello"))
        assertEquals(Before.Clear, app.before(Draft("and this")) { error("not asked") })
        assertEquals(Before.Clear, app.before(Draft("hello"), session = "other") { error("not asked") })
    }

    @Test
    fun aReplacedPhotoMakesItAnotherMessage() = runTest {
        val sent = Draft("look", listOf(ImageAttachment("photo.png", "first")))
        val replaced = Draft("look", listOf(ImageAttachment("photo.png", "second")))
        val app = app()
        app.lose(sent)
        app.drafts.save(DESK, S, replaced)
        assertEquals(Before.Clear, app.before(replaced) { error("not asked") })
        app.messages.resolve { _, _ -> MessageOutcome.Sent }
        advanceUntilIdle()
        assertEquals(replaced, kept())
    }

    @Test
    fun aLossThePersonWasToldOfIsNotSaidAgainNextTime() = runTest {
        app().lose(Draft("hello"))
        advanceUntilIdle()
        assertFalse(app().only.untold)

        val away = app()
        val key = away.begin(Draft("hello again"))
        away.messages.goes(key, null)
        away.messages.lost(key, told = false)
        advanceUntilIdle()
        assertTrue(away.only.untold)
        assertTrue(app().only.untold)
    }

    @Test
    fun anOlderComputersRefusalMayHideThatTheMessageArrived() = runTest {
        val app = app()
        val unavailable = RequestFailed(RemoteError(ErrorCode.Unavailable, "gone"))
        val key = app.begin(Draft("hello"))
        assertFalse(app.messages.mayHaveArrived(key, unavailable), "its files were still going")
        app.messages.goes(key, null)
        assertTrue(app.messages.mayHaveArrived(key, unavailable))
        assertFalse(app.messages.mayHaveArrived(key, RequestFailed(RemoteError(ErrorCode.NotFound, "ended"))))
        app.messages.goes(key, "service")
        assertFalse(app.messages.mayHaveArrived(key, unavailable), "a newer one says when it can't tell")
        assertTrue(app.messages.mayHaveArrived(key, ConnectionLost("gone")))
    }

    @Test
    fun aMessageThePersonStoppedIsOnlyADraft() = runTest {
        val app = app()
        app.begin(Draft("hello"))
        app.messages.stopped(S)
        advanceUntilIdle()
        assertEquals(emptyList(), app().left)
        assertEquals(Draft("hello"), kept())
    }

    @Test
    fun aMessageFollowsItsChatToAnotherSession() = runTest {
        val app = app()
        val key = app.begin(Draft("hello"))
        app.drafts.move(DESK, S, "next")
        app.messages.moved(S, "next")
        app.messages.goes(key, "service")
        app.messages.lost(key, told = true)
        assertEquals("next", app.only.message.session)
        assertEquals("next", app().only.message.session)
        app.messages.resolve { _, _ -> MessageOutcome.Sent }
        advanceUntilIdle()
        assertNull(kept("next"))
    }

    @Test
    fun discardingForgetsTheDraftAndBeingToldKeepsIt() = runTest {
        app().begin(Draft("hello"))
        val app = app()
        app.messages.told("key 1")
        advanceUntilIdle()
        assertFalse(app().only.untold)
        assertEquals(Draft("hello"), kept())
        app.messages.discard("key 1")
        advanceUntilIdle()
        assertEquals(emptyList(), app().left)
        assertNull(kept())
    }

    @Test
    fun oldMessagesAreForgottenAndAnotherComputersAreItsOwn() = runTest {
        app().begin(Draft("hello"))
        // Another computer's is neither shown there nor lost.
        assertEquals(emptyList(), app("laptop").left)
        advanceUntilIdle()
        assertEquals(1, app().left.size, "another computer's stays for when it shows")
        now += 8.days.inWholeMilliseconds
        assertEquals(emptyList(), app("laptop").left)
        advanceUntilIdle()
        assertEquals(emptyMap(), disk)
    }

    @Test
    fun aRemovedComputersMessagesGo() = runTest {
        val writer = StandardTestDispatcher(testScheduler)
        app().begin(Draft("hello"))
        val sends = SendsUnderWay(store, this, { now }, writer)
        sends.forgetAll("laptop")
        advanceUntilIdle()
        assertEquals(1, disk.size)
        sends.forgetAll(DESK)
        advanceUntilIdle()
        assertEquals(emptyMap(), disk)
    }

    @Test
    fun aLossOnTheComputerLeftBehindShowsOnceItIsBack() = runTest {
        val app = app()
        val key = app.begin(Draft("hello"))
        app.messages.goes(key, "service")
        app.messages.load("laptop")
        app.messages.lost(key, told = true)
        assertEquals(emptyList(), app.left)
        app.messages.resolve { _, _ -> error("not this computer's to say") }
        app.messages.load(DESK)
        assertEquals(key, app.only.message.key)
    }

    @Test
    fun whatWentWithAMessageReadsAsAList() {
        val files = listOf(DraftFile("1", "build.log", 1, ""), DraftFile("2", "notes.pdf", 1, ""))
        val message = SentMessage("key", DESK, S, "Fix login", "")
        assertNull(attachmentsOf(message))
        assertEquals("1 photo", attachmentsOf(message.copy(photos = listOf("a"))))
        assertEquals("build.log, notes.pdf and 2 photos", attachmentsOf(message.copy(photos = listOf("a", "b"), files = files)))
    }
}
