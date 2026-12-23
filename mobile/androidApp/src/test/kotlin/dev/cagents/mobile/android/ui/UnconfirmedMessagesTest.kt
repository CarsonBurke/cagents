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
import kotlinx.coroutines.async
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
        val messages = UnconfirmedMessages(SendsUnderWay(store, this, { now }, writer), drafts, { "key ${++keys}" }, { now }, said::add)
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
        app.messages.ended(key, unknown = false)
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
        app.messages.ended(first, unknown = true)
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
        app.messages.ended(key, unknown = true)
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
    fun oldMessagesAreForgottenAndAnotherComputersKept() = runTest {
        app().begin(Draft("hello"))
        assertEquals(1, app().left.size)
        now += 8.days.inWholeMilliseconds
        assertEquals(emptyList(), app().left)
        advanceUntilIdle()
        app().begin(Draft("hello"))
        // Another computer's is neither shown there nor lost.
        assertEquals(emptyList(), app("laptop").left)
        advanceUntilIdle()
        assertEquals(1, app().left.size)
    }

    @Test
    fun whatWentWithAMessageReadsAsAList() {
        val files = listOf(DraftFile("1", "build.log", 1, ""), DraftFile("2", "notes.pdf", 1, ""))
        val message = SentMessage("key", DESK, S, "Fix login", "")
        assertNull(attachmentsOf(message))
        assertEquals("1 photo", attachmentsOf(message.copy(photos = 1)))
        assertEquals("build.log, notes.pdf and 2 photos", attachmentsOf(message.copy(photos = 2, files = files)))
        assertTrue(message.copy(photos = 1).isOf(Draft(images = listOf(ImageAttachment("a.png", "")))))
    }
}
